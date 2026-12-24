//! The palette (`src/features/palette/Palette.tsx`): search field, sections
//! and rows, reorder and category drags, file drag-out, the result context
//! menu, empty and error states, and the footer.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, App, Bounds, Context, DispatchPhase, Entity, FocusHandle, Focusable, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, ScrollHandle,
    ScrollWheelEvent, Styled, Task, Timer, Window, canvas, deferred, div, point, prelude::*, px, relative,
};

use crate::components::settings_sheet::display_shortcut;
use crate::components::text_input::{Changed, TextInput};
use crate::components::focus;
use crate::components::power_menu::PowerMenu;
use crate::components::ui::{
    IconButtonProps, icon_button, kbd, row_icon, section_label, text_width, title_tooltip, truncate, weight,
};
use crate::state::app::theme;
use crate::features::palette::palette_search_input::{
    SearchInputProps, SearchKey, input_style, render_search_input, search_key,
};
use crate::features::palette::result_context_menu::{
    MenuChoice, MenuEvent, ResultContextMenu, menu_position_for,
};
use crate::features::palette::sections::{Section, is_clipboard_kind};
use crate::features::updater::update_control::UpdateControl;
use crate::gfx::{Tween, icon, motion_ms, r, rotated, zoomed};
use crate::lib::bridge::{self, BackendEvent};
use crate::lib::row_detail::{confirm_prompt, enter_verb, fit_path, is_path, row_detail};
use crate::lib::types::{
    FileSearchError, FileSearchErrorKind, PINNED_APP_LIMIT, PaletteItem, reorder_app_groups, reorder_pinned_apps,
    reorder_quick_access, reorder_sections,
};
use crate::state::app::{AppState, ToastKind, app_state};
use crate::state::palette::{PaletteEvent, PaletteState, palette_state, run_action};
use crate::theme::{Rgba, TRANSPARENT, Theme, fade, hsla, motion, shadow, tabular_nums, white};
use crate::transition::{self, Timing};

use super::{FRAME_INSET, RESULT_ICON_SIZE, RESULT_LABEL_GAP, RESULT_ROW_INSET};

/// Palette.tsx: `Math.hypot(dx, dy) >= 4`.
const DRAG_THRESHOLD: f32 = 4.0;
const SEARCH_PLACEHOLDER: &str = "Search files, folders, and apps\u{2026}";
/// A section header with its paddings. The reorder grip (24 px) is only in
/// the idle view, and the header keeps its height without it.
const SECTION_HEADER_HEIGHT: f32 = 36.0;
/// The space between two row highlights. It belongs to the rows' hit areas.
const ROW_GAP: f32 = 2.0;
/// The space above and below the icon of a row.
const ROW_PADDING: f32 = 6.0;
const ROW_HEIGHT: f32 = RESULT_ICON_SIZE + 2.0 * ROW_PADDING;
/// From one row to the next.
const ROW_STEP: f32 = ROW_HEIGHT + ROW_GAP;
/// The header of an app collection.
const GROUP_HEADER_HEIGHT: f32 = 30.0;
/// The margin, the line, and the padding between two app collections.
const GROUP_GAP: f32 = 9.0;
/// The "Other apps" divider: margin, paddings, and one line of 11 px text.
const OTHER_APPS_HEIGHT: f32 = 20.0 + 11.0 * 1.45;
/// The file error above the list, with its margin.
const NOTICE_HEIGHT: f32 = 52.0;
const LIST_BOTTOM: f32 = 8.0;
/// animatePreviewOut.
const PREVIEW_LEAVE_MS: u64 = 110;
/// `reorder-drag-pickup`.
const PREVIEW_PICKUP_MS: u64 = 120;

/// A CSS `inset 0 0 0 1px` ring drawn as a layout border (1 CSS px, scaled by
/// the zoom). The caller takes the same width off the padding or size.
fn ring<E: Styled>(element: E, color: Rgba) -> E {
    element.border_t(r(1.)).border_r(r(1.)).border_b(r(1.)).border_l(r(1.)).border_color(hsla(color))
}

/// The `(opacity, scale)` of a drag preview: `reorder-drag-pickup` (from
/// opacity .72 and `scale(.96)`, 120 ms ease-out-soft) or, once `leaving`,
/// `reorder-drag-out` (to the same values, 110 ms ease-out-soft). The scale is
/// around the center. Reduced motion shows the end frame (`0.01ms`).
fn preview_motion(picked_at: Option<Instant>, leaving: Option<Instant>, window: &mut Window) -> (f32, f32) {
    let progress = |since: Instant, ms: u64| {
        let duration = motion_ms(ms);
        if duration == 0 { 1.0 } else { (since.elapsed().as_millis() as f32 / duration as f32).min(1.0) }
    };
    // `e` runs from the picked-up look (0) to the resting look (1).
    let (t, e) = match (leaving, picked_at) {
        (Some(since), _) => {
            let t = progress(since, PREVIEW_LEAVE_MS);
            (t, 1.0 - motion::ease_out_soft(t))
        }
        (None, Some(since)) => {
            let t = progress(since, PREVIEW_PICKUP_MS);
            (t, motion::ease_out_soft(t))
        }
        (None, None) => (1.0, 1.0),
    };
    if t < 1.0 {
        window.request_animation_frame();
    }
    (0.72 + 0.28 * e, 0.96 + 0.04 * e)
}

#[derive(Clone, Debug)]
struct ReorderDragState {
    item: Rc<PaletteItem>,
    start: Point<Pixels>,
    pos: Point<Pixels>,
    active: bool,
    /// When the drag crossed the threshold: the preview's pickup animation starts here.
    picked_at: Option<Instant>,
    target_item_id: Option<String>,
}

#[derive(Clone, Debug)]
struct FileDragState {
    item: Rc<PaletteItem>,
    start: Point<Pixels>,
    /// The press was on the row, not on its grip: the row's own click runs it.
    from_row: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CategoryKind {
    Section,
    Group,
}

#[derive(Clone, Debug)]
struct CategoryDragState {
    kind: CategoryKind,
    id: String,
    label: String,
    start: Point<Pixels>,
    pos: Point<Pixels>,
    active: bool,
    picked_at: Option<Instant>,
    target_id: Option<String>,
}

#[derive(Clone, Copy)]
struct CategoryGripProps<'a> {
    kind: CategoryKind,
    id: &'a str,
    label: &'a str,
    header_group: &'a str,
    dragging: bool,
}

/// Mutually exclusive pointer drag state owned by the palette view.
enum DragState {
    Idle,
    Reorder(ReorderDragState),
    Category(CategoryDragState),
    FilePending(FileDragState),
    FileNative { item: Rc<PaletteItem>, _task: Task<()> },
}

impl DragState {
    fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }

    fn is_native(&self) -> bool {
        matches!(self, Self::FileNative { .. })
    }
}

fn reorder_item_id(item: &PaletteItem) -> Option<String> {
    if let Some(app_id) = item.app_id() {
        return Some(format!("app:{app_id}"));
    }
    item.quick_access_kind.as_ref().map(|kind| format!("quick:{kind}"))
}

/// The bounds of the rows by their index in the flat list. Every frame writes
/// them all, so they are a list and not a map.
#[derive(Default)]
struct RowPlaces(Vec<Option<Bounds<Pixels>>>);

impl RowPlaces {
    fn get(&self, index: usize) -> Option<Bounds<Pixels>> {
        self.0.get(index).copied().flatten()
    }

    fn clear(&mut self) {
        self.0.clear();
    }

    fn insert(&mut self, index: usize, bounds: Bounds<Pixels>) {
        if index >= self.0.len() {
            self.0.resize(index + 1, None);
        }
        self.0[index] = Some(bounds);
    }
}

/// Hit-test targets recorded during prepaint (A6), in window coordinates.
#[derive(Default)]
struct HitTargets {
    rows: RowPlaces,
    reorder: Vec<(String, Bounds<Pixels>)>,
    sections: Vec<(String, Bounds<Pixels>)>,
    groups: Vec<(String, Bounds<Pixels>)>,
    viewport: Option<Bounds<Pixels>>,
    /// The results' scroll offset when the bounds above were recorded.
    painted_offset: Point<Pixels>,
    /// A row box showed in the viewport and the next frame builds it.
    refresh_scheduled: bool,
}

/// The top of each row in the content of the list, and the height of the
/// content, in CSS px. Rows and headers have fixed heights, so the places are
/// known before a frame is laid out.
struct RowPlan {
    tops: Vec<f32>,
    height: f32,
}

impl RowPlan {
    fn new(sections: &[Section], notice: bool) -> Self {
        let mut plan = Self { tops: Vec::new(), height: if notice { NOTICE_HEIGHT } else { 0. } };
        for section in sections {
            plan.height += SECTION_HEADER_HEIGHT;
            let groups = section.groups.as_deref().unwrap_or_default();
            for (index, group) in groups.iter().enumerate() {
                plan.height += GROUP_HEADER_HEIGHT + if index > 0 { GROUP_GAP } else { 0. };
                plan.add_rows(group.items.len());
            }
            if !groups.is_empty() && !section.items.is_empty() {
                plan.height += OTHER_APPS_HEIGHT;
            }
            plan.add_rows(section.items.len());
        }
        plan.height += LIST_BOTTOM;
        plan
    }

    fn add_rows(&mut self, count: usize) {
        for _ in 0..count {
            self.tops.push(self.height);
            self.height += ROW_STEP;
        }
    }

    /// The rows that cross the content from `from` to `to`.
    fn rows_between(&self, from: f32, to: f32) -> Range<usize> {
        let start = self.tops.partition_point(|top| top + ROW_STEP <= from);
        start..self.tops.partition_point(|top| *top < to).max(start)
    }
}

/// The rows that a frame builds. The others are not on screen: a frame that
/// built every app (or 500 files) took 16-30 ms. One empty box stands for each
/// run of them, so the layout, the scroll range, and the hit targets stay the same.
struct RowCulling {
    /// Around the scroll position, and around the place where it ends up when
    /// the list got shorter than that.
    built: [Range<usize>; 2],
}

impl RowCulling {
    /// Rows this far out of view are built too.
    const MARGIN: f32 = 2. * ROW_STEP;

    fn new(plan: &RowPlan, top: f32, view_height: f32) -> Self {
        let around = |top: f32| plan.rows_between(top - Self::MARGIN, top + view_height + Self::MARGIN);
        Self { built: [around(top), around(top.min(plan.height - view_height).max(0.))] }
    }

    fn hides(&self, index: usize) -> bool {
        !self.built.iter().any(|rows| rows.contains(&index))
    }
}

pub struct Palette {
    palette: Entity<PaletteState>,
    app: Entity<AppState>,
    pub input: Entity<TextInput>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    /// The focus already scrolled into view.
    revealed: Option<FocusHandle>,
    wheel: Rc<RefCell<crate::gfx::WheelScroll>>,
    targets: Rc<RefCell<HitTargets>>,
    drag: DragState,
    pending_point: Option<Point<Pixels>>,
    frame_scheduled: bool,
    suppress_click: bool,
    leaving_preview: Option<(ReorderDragState, Instant)>,
    leave_task: Option<Task<()>>,
    result_menu: Option<Entity<ResultContextMenu>>,
    result_menu_sub: Option<gpui::Subscription>,
    power_menu: Entity<PowerMenu>,
    update_control: Entity<UpdateControl>,
    announce_loading: bool,
    announce_task: Option<Task<()>>,
    reveal_pending: bool,
    /// The last pointer position a row saw move: Windows repeats a move
    /// message at the same spot, which must not take the selection back from
    /// the keyboard.
    row_pointer: Option<Point<Pixels>>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl Palette {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let palette = palette_state(cx);
        let app = app_state(cx);
        let (t, _) = theme(cx);
        let input = cx.new(|cx| {
            let mut input = TextInput::new(SEARCH_PLACEHOLDER, input_style(&t), cx);
            input.ctrl_backspace_clears = true;
            input
        });
        input.read(cx).focus(window);
        let input_sub = cx.subscribe(&input, |this, _, event: &Changed, cx| {
            let text = event.0.to_string();
            this.palette.update(cx, |palette, cx| palette.set_query(&text, cx));
        });
        let palette_sub = cx.subscribe(&palette, |this, _, event: &PaletteEvent, cx| match event {
            PaletteEvent::SelectionChanged => {
                this.reveal_pending = true;
                cx.notify();
            }
        });
        let observe_palette = cx.observe(&palette, |this, palette, cx| {
            // A controlled `value`: reset() and query changes from code reach the field.
            let query = palette.read(cx).query.clone();
            this.input.update(cx, |input, cx| input.set_text(query, cx));
            this.sync_loading_announcement(cx);
            cx.notify();
        });
        let observe_app = cx.observe(&app, |_, _, cx| cx.notify());
        let hub = bridge::event_hub(cx);
        let hub_sub = cx.subscribe(&hub, |this, _, event: &BackendEvent, cx| {
            if matches!(event, BackendEvent::CloseRequested | BackendEvent::DismissTransientUi)
                && let Some(menu) = this.result_menu.clone()
            {
                menu.update(cx, |menu, cx| menu.close(false, false, cx));
            }
        });
        let power_menu = cx.new(PowerMenu::new);
        let update_control = cx.new(UpdateControl::new);
        Self {
            palette,
            app,
            input,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            revealed: None,
            wheel: Rc::default(),
            targets: Rc::default(),
            drag: DragState::Idle,
            pending_point: None,
            frame_scheduled: false,
            suppress_click: false,
            leaving_preview: None,
            leave_task: None,
            result_menu: None,
            result_menu_sub: None,
            power_menu,
            update_control,
            announce_loading: false,
            announce_task: None,
            reveal_pending: false,
            row_pointer: None,
            _subscriptions: vec![input_sub, palette_sub, observe_palette, observe_app, hub_sub],
        }
    }

    /// Focuses the search field with the caret at the end.
    pub fn focus_search(&self, window: &mut Window, cx: &mut App) {
        self.input.update(cx, |input, cx| {
            input.focus_quietly(window, cx);
            input.move_to_end(cx);
        });
    }

    /// EmptyState: the loading copy appears only after 200 ms.
    fn sync_loading_announcement(&mut self, cx: &mut Context<Self>) {
        let palette = self.palette.read(cx);
        let loading = if palette.query.is_empty() { !palette.apps_loaded } else { palette.files_busy() };
        if !loading {
            self.announce_task = None;
            self.announce_loading = false;
            return;
        }
        if self.announce_task.is_none() && !self.announce_loading {
            self.announce_task = Some(cx.spawn(async move |this, cx| {
                Timer::after(Duration::from_millis(200)).await;
                let _ = this.update(cx, |this, cx| {
                    this.announce_task = None;
                    this.announce_loading = true;
                    cx.notify();
                });
            }));
        }
    }

    /* ---------------- commands ---------------- */

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        let (open_settings, query_empty) =
            (self.app.read(cx).open_settings, self.palette.read(cx).query.is_empty());
        if open_settings {
            self.app.update(cx, |app, cx| app.set_open_settings(false, cx));
        } else if !query_empty {
            self.palette.update(cx, |palette, cx| palette.set_query("", cx));
        } else {
            bridge::emit_event(BackendEvent::CloseRequested, cx);
        }
    }

    fn on_search_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let composing = self.input.read(cx).is_composing();
        // Escape also cancels a drag in progress (a window keydown listener).
        if event.keystroke.key == "escape" && !self.drag.is_idle() {
            self.cancel_drags(cx);
        }
        // The search field's `onKeyDown`: a focused button gets no palette
        // keys, except the ones that take the keyboard back to the field.
        if !self.input.read(cx).focus_handle(cx).is_focused(window) {
            if self.return_to_search(event, window, cx) {
                self.on_search_key(event, window, cx);
            }
            return;
        }
        let Some(command) = search_key(event, composing) else { return };
        cx.stop_propagation();
        match command {
            SearchKey::Move(delta) => self.palette.update(cx, |p, cx| p.move_selection(delta, cx)),
            SearchKey::RunSelected => self.palette.update(cx, |p, cx| p.run_selected(cx)),
            SearchKey::OpenSelectedMenu => self.open_selected_menu(window, cx),
            SearchKey::Shortcut(choice) => self.run_menu_shortcut(choice, window, cx),
            SearchKey::Dismiss => self.dismiss(cx),
            SearchKey::Close => bridge::emit_event(BackendEvent::CloseRequested, cx),
            SearchKey::ClearQuery => self.palette.update(cx, |p, cx| p.set_query("", cx)),
        }
    }

    /// A palette button holds the focus (the settings button after the sheet
    /// closes, a footer button after Tab): text goes into the search field,
    /// and Escape moves the focus there and returns true so the field handles
    /// it. Without this, typing and Escape did nothing until a click. Open
    /// menus and the settings sheet keep their keys.
    fn return_to_search(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.result_menu.is_some() || self.power_menu.read(cx).is_open() || self.app.read(cx).open_settings {
            return false;
        }
        let keystroke = &event.keystroke;
        let modifiers = &keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return false;
        }
        // Space keeps pressing the focused button.
        let text = keystroke.key_char.clone().filter(|text| !text.trim().is_empty() && !text.chars().any(char::is_control));
        if text.is_none() && keystroke.key != "escape" {
            return false;
        }
        self.input.update(cx, |input, _| input.wake());
        self.input.read(cx).focus(window);
        let Some(text) = text else { return true };
        // The key is handled here, so Windows sends no WM_CHAR for it.
        cx.stop_propagation();
        self.input.update(cx, |input, cx| input.insert_text(&text, window, cx));
        false
    }

    fn open_selected_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (selected, item) = {
            let palette = self.palette.read(cx);
            (palette.selected, palette.flat_items.get(palette.selected).cloned())
        };
        // Every result has a menu: Open is always in it.
        let Some(item) = item else { return };
        let bounds = self.targets.borrow().rows.get(selected);
        let viewport = window.viewport_size();
        let point = match bounds {
            Some(b) => point(b.right() - px(12. * self.zoom(cx)), b.top() + px(12. * self.zoom(cx))),
            None => point(viewport.width / 2., viewport.height / 2.),
        };
        self.open_result_menu(item, selected, point, window, cx);
    }

    /// A context menu item's own shortcut, on the selected row.
    fn run_menu_shortcut(&mut self, choice: MenuChoice, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = self.palette.update(cx, |p, cx| p.selected_item(cx)) else { return };
        if choice.is_available(&item) {
            self.choose_menu_action(choice, item, window, cx);
        } else {
            self.app.update(cx, |app, cx| {
                app.show_toast(format!("{} is not available", choice.label()), Some(item.title.to_string()), ToastKind::Error, cx)
            });
        }
    }

    fn zoom(&self, cx: &App) -> f32 {
        f32::from(self.app.read(cx).settings.view_zoom as u16) / 100.0
    }

    fn open_result_menu(
        &mut self,
        item: Rc<PaletteItem>,
        index: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.palette.update(cx, |p, cx| p.select(index, cx));
        let zoom = self.zoom(cx);
        let size = window.viewport_size();
        let viewport = (f32::from(size.width) / zoom, f32::from(size.height) / zoom);
        let position = menu_position_for(position, &item, zoom, viewport);
        let menu = cx.new(|cx| ResultContextMenu::new(item, position, window, cx));
        let sub = cx.subscribe_in(&menu, window, |this, menu, event: &MenuEvent, window, cx| match event {
            MenuEvent::Chose(choice) => {
                let item = menu.read(cx).item.clone();
                this.result_menu = None;
                this.choose_menu_action(*choice, item, window, cx);
                this.focus_search_later(window, cx);
            }
            MenuEvent::Closed { restore_focus } => {
                this.result_menu = None;
                if *restore_focus {
                    this.focus_search_later(window, cx);
                }
                cx.notify();
            }
        });
        self.result_menu_sub = Some(sub);
        self.result_menu = Some(menu);
        cx.notify();
    }

    fn focus_search_later(&self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input.clone();
        window.on_next_frame(move |window, cx| input.read(cx).focus(window));
        cx.notify();
    }

    fn choose_menu_action(&mut self, choice: MenuChoice, item: Rc<PaletteItem>, _window: &mut Window, cx: &mut Context<Self>) {
        let app = self.app.clone();
        match choice {
            MenuChoice::Open => self.palette.update(cx, |p, cx| p.run_item(item, cx)),
            MenuChoice::CopyAsPath => {
                if let Some(path) = item.copy_path.clone() {
                    // Explorer's "Copy as path" quotes the path.
                    bridge::copy_text(&format!("\"{path}\""), cx);
                    app.update(cx, |app, cx| app.show_toast("Copied path", Some(path.into()), ToastKind::Success, cx));
                }
            }
            MenuChoice::OpenLocation => {
                if let Some(action) = item.open_location() {
                    let task = run_action(action, cx);
                    cx.spawn(async move |_, cx| {
                        if let Err(error) = task.await {
                            let _ = app.update(cx, |app, cx| {
                                app.show_toast("Could not open location", Some(error), ToastKind::Error, cx)
                            });
                        }
                    })
                    .detach();
                }
            }
            MenuChoice::RunAsAdmin => self.palette.update(cx, |p, cx| p.run_item_as_admin(item, cx)),
            MenuChoice::ToggleTaskbarPin(was_pinned) => {
                let Some(action) = item.toggle_taskbar_pin() else { return };
                let task = run_action(action, cx);
                cx.spawn(async move |_, cx| {
                    let result = task.await;
                    let _ = app.update(cx, |app, cx| match result {
                        Ok(()) => app.show_toast(
                            if was_pinned { "Unpinned from taskbar" } else { "Pinned to taskbar" },
                            Some(item.title.to_string()),
                            ToastKind::Success,
                            cx,
                        ),
                        Err(error) => {
                            let message = error.to_string();
                            if !was_pinned && message.contains(prism_vocab::MANUAL_PIN_REQUIRED) {
                                app.show_toast(
                                    "Windows blocks automatic pinning",
                                    Some(format!(
                                        "Open {}, then right-click its taskbar icon and choose \"Pin to taskbar\".",
                                        item.title
                                    )),
                                    ToastKind::Error,
                                    cx,
                                );
                            } else {
                                app.show_toast("Could not update taskbar pin", Some(message), ToastKind::Error, cx);
                            }
                        }
                    });
                })
                .detach();
            }
            MenuChoice::ShowProperties => {
                let Some(action) = item.show_properties() else { return };
                let task = run_action(action, cx);
                cx.spawn(async move |_, cx| {
                    if let Err(error) = task.await {
                        let _ = app.update(cx, |app, cx| {
                            app.show_toast("Could not open properties", Some(error.to_string()), ToastKind::Error, cx)
                        });
                    }
                })
                .detach();
            }
        }
    }

    fn toggle_pin(&mut self, item: &PaletteItem, window: &mut Window, cx: &mut Context<Self>) {
        let Some(app_id) = item.app_id().map(|id| id.to_string()) else { return };
        let pinned_apps = self.app.read(cx).settings.pinned_apps.clone();
        let title = item.title.to_string();
        if pinned_apps.contains(&app_id) {
            self.app.update(cx, |app, cx| {
                app.update_settings(cx, |s| s.pinned_apps.retain(|candidate| candidate != &app_id));
                app.show_toast("Unpinned", Some(title), ToastKind::Success, cx);
            });
            self.focus_search_later(window, cx);
            return;
        }
        if pinned_apps.len() >= PINNED_APP_LIMIT {
            self.app.update(cx, |app, cx| {
                app.show_toast("Pin limit reached", Some(format!("Unpin an app before adding {title}")), ToastKind::Success, cx)
            });
            return;
        }
        self.app.update(cx, |app, cx| {
            app.update_settings(cx, |s| s.pinned_apps.push(app_id));
            app.show_toast("Pinned", Some(title), ToastKind::Success, cx);
        });
        self.focus_search_later(window, cx);
    }

    fn toggle_app_group(&mut self, group_id: &str, cx: &mut Context<Self>) {
        let group_id = group_id.to_owned();
        self.app.update(cx, |app, cx| {
            app.update_settings(cx, |s| {
                for group in &mut s.app_groups {
                    if group.id == group_id {
                        group.collapsed = !group.collapsed;
                    }
                }
            })
        });
    }

    fn reorder_item(&mut self, source: &PaletteItem, target_item_id: &str, cx: &mut Context<Self>) {
        let settings = self.app.read(cx).settings.clone();
        if let (Some(app_id), Some(target)) = (source.app_id(), target_item_id.strip_prefix("app:")) {
            let pinned = reorder_pinned_apps(&settings.pinned_apps, app_id, target);
            if pinned != settings.pinned_apps {
                self.app.update(cx, |app, cx| app.update_settings(cx, |s| s.pinned_apps = pinned));
            }
            return;
        }
        if let (Some(kind), Some(target)) = (&source.quick_access_kind, target_item_id.strip_prefix("quick:")) {
            let quick = reorder_quick_access(&settings.quick_access, kind, target);
            if quick != settings.quick_access {
                self.app.update(cx, |app, cx| app.update_settings(cx, |s| s.quick_access = quick));
            }
        }
    }

    /// The grip's Up and Down keys (`moveItem`): swap with the neighbor.
    fn move_item(&mut self, item: &PaletteItem, direction: i32, cx: &mut Context<Self>) {
        let settings = self.app.read(cx).settings.clone();
        let neighbor = |list: &[String], id: &str| {
            let index = list.iter().position(|candidate| candidate == id)? as i32 + direction;
            usize::try_from(index).ok().and_then(|index| list.get(index)).cloned()
        };
        if let Some(app_id) = item.app_id() {
            if let Some(target) = neighbor(&settings.pinned_apps, app_id) {
                self.reorder_item(item, &format!("app:{target}"), cx);
            }
            return;
        }
        if let Some(kind) = &item.quick_access_kind
            && let Some(target) = neighbor(&settings.quick_access, kind)
        {
            self.reorder_item(item, &format!("quick:{target}"), cx);
        }
    }

    /* ---------------- pointer drags (A6) ---------------- */

    fn start_reorder_drag(&mut self, item: Rc<PaletteItem>, position: Point<Pixels>, cx: &mut Context<Self>) {
        if self.drag.is_native() {
            return;
        }
        self.drag = DragState::Reorder(ReorderDragState {
            item,
            start: position,
            pos: position,
            active: false,
            picked_at: None,
            target_item_id: None,
        });
        cx.notify();
    }

    fn start_file_drag(&mut self, item: Rc<PaletteItem>, position: Point<Pixels>, from_row: bool, cx: &mut Context<Self>) {
        if self.drag.is_native() {
            return;
        }
        self.drag = DragState::FilePending(FileDragState { item, start: position, from_row });
        cx.notify();
    }

    fn start_category_drag(&mut self, kind: CategoryKind, id: String, label: String, position: Point<Pixels>, cx: &mut Context<Self>) {
        if self.drag.is_native() {
            return;
        }
        self.drag = DragState::Category(CategoryDragState {
            kind,
            id,
            label,
            start: position,
            pos: position,
            active: false,
            picked_at: None,
            target_id: None,
        });
        cx.notify();
    }

    /// One apply per frame, like the original's requestAnimationFrame coalescing (A9).
    fn pointer_move(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if self.drag.is_idle() || self.drag.is_native() {
            return;
        }
        self.pending_point = Some(position);
        if self.frame_scheduled {
            return;
        }
        self.frame_scheduled = true;
        let weak = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.frame_scheduled = false;
                if let Some(position) = this.pending_point.take() {
                    this.apply_drag(position, window, cx);
                }
            });
        });
        cx.notify();
    }

    fn crossed(start: Point<Pixels>, position: Point<Pixels>, zoom: f32) -> bool {
        let dx = f32::from(position.x - start.x) / zoom;
        let dy = f32::from(position.y - start.y) / zoom;
        (dx * dx + dy * dy).sqrt() >= DRAG_THRESHOLD
    }

    fn target_at(targets: &[(String, Bounds<Pixels>)], viewport: Option<Bounds<Pixels>>, position: Point<Pixels>) -> Option<&str> {
        if viewport.is_some_and(|v| !v.contains(&position)) {
            return None;
        }
        targets.iter().find(|(_, bounds)| bounds.contains(&position)).map(|(id, _)| id.as_str())
    }

    fn apply_drag(&mut self, position: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let zoom = self.zoom(cx);
        let mut launch_file_item: Option<Rc<PaletteItem>> = None;
        match &mut self.drag {
            DragState::Reorder(drag) => {
                let targets = self.targets.borrow();
                let active = drag.active || Self::crossed(drag.start, position, zoom);
                let hovered = if active { Self::target_at(&targets.reorder, targets.viewport, position) } else { None };
                let source = reorder_item_id(&drag.item);
                let same_group = hovered.map(|h| h.split(':').next()) == source.as_deref().map(|s| s.split(':').next());
                drag.target_item_id =
                    hovered.filter(|h| Some(*h) != source.as_deref() && same_group).map(str::to_owned);
                drag.pos = position;
                if active && !drag.active {
                    drag.picked_at = Some(Instant::now());
                }
                drag.active = active;
            }
            DragState::Category(drag) => {
                let targets = self.targets.borrow();
                let active = drag.active || Self::crossed(drag.start, position, zoom);
                let list = if drag.kind == CategoryKind::Section { &targets.sections } else { &targets.groups };
                let hovered = if active { Self::target_at(list, targets.viewport, position) } else { None };
                drag.target_id = hovered.filter(|h| *h != drag.id).map(str::to_owned);
                drag.pos = position;
                if active && !drag.active {
                    drag.picked_at = Some(Instant::now());
                }
                drag.active = active;
            }
            DragState::FilePending(drag) => {
                if Self::crossed(drag.start, position, zoom) {
                    launch_file_item = Some(drag.item.clone());
                }
            }
            DragState::Idle | DragState::FileNative { .. } => {}
        }
        if let Some(item) = launch_file_item {
            self.start_native_file_drag(item, window, cx);
        }
        cx.notify();
    }

    /// The OLE drag runs from a foreground task outside every GPUI callback (A7).
    fn start_native_file_drag(&mut self, item: Rc<PaletteItem>, window: &mut Window, cx: &mut Context<Self>) {
        let paths: Vec<String> = item.shell_path.iter().map(|path| path.to_string()).collect();
        let app = self.app.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let drag = cx.update(|_, cx| bridge::shell(cx).start_file_drag(paths, cx));
            if let Ok(task) = drag
                && let Err(error) = task.await
            {
                let _ = app.update(cx, |app, cx| {
                    app.show_toast("Could not drag file", Some(error), ToastKind::Error, cx)
                });
            }
            let _ = this.update(cx, |this, cx| {
                if this.drag.is_native() {
                    this.drag = DragState::Idle;
                }
                cx.notify();
            });
        });
        self.drag = DragState::FileNative { item, _task: task };
    }

    /// Ends the captured pointer. Returns true when a drag happened (the release
    /// is then not an activation).
    fn pointer_up(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(position) = self.pending_point.take() {
            self.apply_drag(position, window, cx);
        }
        if self.drag.is_native() {
            return true;
        }
        let dragged = match std::mem::replace(&mut self.drag, DragState::Idle) {
            DragState::Reorder(drag) => {
                let active = drag.active;
                if active
                    && let Some(target) = drag.target_item_id.clone()
                {
                    self.reorder_item(&drag.item, &target, cx);
                }
                if active {
                    self.animate_preview_out(drag, cx);
                }
                active
            }
            DragState::Category(drag) => {
                if drag.active
                    && let Some(target) = drag.target_id.clone()
                {
                    let settings = self.app.read(cx).settings.clone();
                    match drag.kind {
                        CategoryKind::Section => {
                            let order = reorder_sections(&settings.section_order, &drag.id, &target);
                            self.app.update(cx, |app, cx| app.update_settings(cx, |s| s.section_order = order));
                        }
                        CategoryKind::Group => {
                            let groups = reorder_app_groups(&settings.app_groups, &drag.id, &target);
                            self.app.update(cx, |app, cx| app.update_settings(cx, |s| s.app_groups = groups));
                        }
                    }
                }
                drag.active
            }
            DragState::FilePending(_) | DragState::Idle => false,
            DragState::FileNative { .. } => true,
        };
        cx.notify();
        dragged
    }

    fn animate_preview_out(&mut self, drag: ReorderDragState, cx: &mut Context<Self>) {
        self.leaving_preview = Some((drag, Instant::now()));
        self.leave_task = Some(cx.spawn(async move |this, cx| {
            Timer::after(Duration::from_millis(PREVIEW_LEAVE_MS)).await;
            let _ = this.update(cx, |this, cx| {
                this.leaving_preview = None;
                cx.notify();
            });
        }));
    }

    fn cancel_drags(&mut self, cx: &mut Context<Self>) {
        self.pending_point = None;
        if !self.drag.is_native() {
            self.drag = DragState::Idle;
        }
        cx.notify();
    }

    /* ---------------- reveal ---------------- */

    /// `scrollIntoView({block: "nearest"})` for the selected row (A10).
    fn reveal_selected(&mut self, cx: &mut Context<Self>) {
        let selected = self.palette.read(cx).selected;
        let targets = self.targets.borrow();
        let (Some(row), Some(viewport)) = (targets.rows.get(selected), targets.viewport) else { return };
        let mut offset = self.scroll.offset();
        // The row bounds are from the last frame; a scroll since then moved the row.
        let row = Bounds { origin: point(row.origin.x, row.origin.y + offset.y - targets.painted_offset.y), size: row.size };
        if row.top() < viewport.top() {
            offset.y += viewport.top() - row.top();
        } else if row.bottom() > viewport.bottom() {
            offset.y -= row.bottom() - viewport.bottom();
        } else {
            return;
        }
        drop(targets);
        // Chromium keeps scroll offsets on whole device pixels.
        offset.y = offset.y.round();
        self.scroll.set_offset(offset);
        cx.notify();
    }
}

impl Focusable for Palette {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/* ---------------- rendering ---------------- */

struct RowFlags {
    index: usize,
    selected: bool,
    pinned: bool,
    reorderable: bool,
    removable: bool,
    dragged: bool,
    drop_target: bool,
}

impl Palette {
    #[allow(clippy::too_many_arguments)]
    fn render_row(&self, item: &Rc<PaletteItem>, scope: &str, flags: RowFlags, t: &Theme, zoom: f32, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let RowFlags { index, selected, pinned, reorderable, removable, dragged, drop_target } = flags;
        let item_reorder_id = reorder_item_id(item);
        let can_reorder = reorderable && item_reorder_id.is_some();
        let can_drag_file = !can_reorder && item.shell_target().is_some();
        let targets = self.targets.clone();
        let reorder_target = can_reorder.then(|| item_reorder_id.clone()).flatten();

        // The selection is the only highlighted row. Pointer movement over a
        // row selects it, so a separate hover color only ever marked a second
        // row: the one under a resting pointer after the keyboard or a new
        // query moved the selection. The highlight moves at once: a fade on
        // every arrow key trails the keyboard and redraws the window for it.
        // One app can show in two sections (Recent and Apps): the keys of the
        // row's buttons include the section.
        let row_key = format!("{scope}/{}", item.id);
        let background = if drop_target {
            t.drop_target_fill()
        } else if selected {
            t.row_selected_fill()
        } else {
            TRANSPARENT
        };
        let row_inset = RESULT_ROW_INSET;
        let row_radius = 10.;
        // The hit area of two neighbor rows meets: a press between two
        // highlights belongs to one of them.
        let hit = div()
            .id(("row", index))
            .group("row")
            .w_full()
            .py(r(ROW_GAP / 2.))
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                // A drag holds the pointer (pointer capture): other rows do not select.
                if !this.drag.is_idle() || this.row_pointer == Some(event.position) {
                    return;
                }
                this.row_pointer = Some(event.position);
                // `onMouseEnter`: hovering selects. Any move also takes the
                // selection back after the keyboard moved it off this row.
                if this.palette.read(cx).selected != index {
                    this.palette.update(cx, |p, cx| p.select(index, cx));
                }
            }))
            .on_click({
                let item = item.clone();
                cx.listener(move |this, _, _, cx| {
                    if std::mem::take(&mut this.suppress_click) {
                        return;
                    }
                    this.cancel_drags(cx);
                    let item = item.clone();
                    this.palette.update(cx, |p, cx| p.run_item(item, cx));
                })
            })
            .on_mouse_down(MouseButton::Right, {
                let item = item.clone();
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    // The menu takes focus; the row must not take it back on
                    // this press (Escape then reaches the menu).
                    window.prevent_default();
                    this.open_result_menu(item.clone(), index, event.position, window, cx);
                })
            })
            .when(can_drag_file, |d| {
                let item = item.clone();
                d.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        // A press on a row button took the focus: it is not a drag.
                        if !window.default_prevented() {
                            this.start_file_drag(item.clone(), event.position, true, cx);
                        }
                    }),
                )
            });
        let mut row = div()
            .relative()
            .flex()
            .items_center()
            .gap(r(RESULT_LABEL_GAP))
            .w_full()
            .py(r(ROW_PADDING))
            .px(r(row_inset))
            .rounded(r(row_radius))
            .bg(hsla(background))
            .map(|d| {
                if drop_target {
                    ring(d, fade(t.accent, 52.0)).shadow(zoomed(vec![shadow(0., 3., 10., 0., fade(t.accent, 9.0))], zoom))
                } else if selected {
                    ring(d, t.row_selected_ring())
                } else {
                    d
                }
            })
            .when(dragged, |d| d.opacity(0.42));
        if selected || drop_target {
            // The selected/drop ring is an inset shadow in CSS; compensate the 1px border.
            row = row.py(r(ROW_PADDING - 1.)).px(r(row_inset - 1.));
        }

        // Record hit targets for drags and reveal (A6).
        row = row.child(
            canvas(
                move |bounds, _, _| {
                    // The plan of the rows out of view stands on this height.
                    debug_assert!((f32::from(bounds.size.height) - ROW_HEIGHT * zoom).abs() < 0.1, "{bounds:?}");
                    let mut targets = targets.borrow_mut();
                    targets.rows.insert(index, bounds);
                    if let Some(id) = &reorder_target {
                        targets.reorder.push((id.clone(), bounds));
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            // The border box: a selected or drop-target row draws its ring as a 1px border.
            .map(|c| {
                let edge = if selected || drop_target { r(-1.) } else { r(0.) };
                c.top(edge).bottom(edge).left(edge).right(edge)
            }),
        );
        if selected && !drop_target {
            row = row.child(
                div()
                    .absolute()
                    .top(r(-1.))
                    .right(r(-1.))
                    .bottom(r(-1.))
                    .left(r(-1.))
                    .rounded(r(row_radius))
                    .border_t(r(1.))
                    .border_color(hsla(white(0.025))),
            );
        }

        // Icon cell. The original gives the icon a drag handler, but the row's
        // full-size open button paints above it (z-0 positioned inside the z-[1]
        // cell), so Chromium never routes a press to it: the icon acts as the row.
        let icon_cell = div().flex_none().child(row_icon(&item.icon, RESULT_ICON_SIZE, t, zoom, window, cx));

        let title_color = if selected { t.fg } else { Rgba { a: t.fg.a * 0.9, ..t.fg } };
        let text_cell = div().flex_1().min_w_0().child(
            truncate(item.title.clone())
                .text_size(r(13.5))
                .line_height(relative(1.25))
                .font_weight(weight(500.))
                .text_color(hsla(title_color)),
        );

        let trailing = self.render_trailing(item, &row_key, index, selected, pinned, can_reorder, can_drag_file, removable, dragged, t, window, cx);
        hit.child(row.child(icon_cell).child(text_cell).child(trailing)).into_any_element()
    }

    /// One empty box in place of the rows `hidden` (see [`RowCulling`]).
    fn hidden_rows(&self, hidden: Range<usize>, zoom: f32, cx: &mut Context<Self>) -> Option<AnyElement> {
        if hidden.is_empty() {
            return None;
        }
        let height = hidden.len() as f32 * ROW_STEP;
        let targets = self.targets.clone();
        let this = cx.entity().downgrade();
        let place = canvas(
            move |bounds, window, _| {
                let mut targets = targets.borrow_mut();
                for (place, index) in hidden.clone().enumerate() {
                    let top = bounds.top() + px((place as f32 * ROW_STEP + ROW_GAP / 2.) * zoom);
                    let size = gpui::size(bounds.size.width, px(ROW_HEIGHT * zoom));
                    targets.rows.insert(index, Bounds { origin: point(bounds.left(), top), size });
                }
                // The list scrolled after this frame was planned: the next one
                // builds the rows.
                if !targets.refresh_scheduled && targets.viewport.is_some_and(|v| v.intersects(&bounds)) {
                    targets.refresh_scheduled = true;
                    let this = this.clone();
                    window.on_next_frame(move |_, cx| {
                        let _ = this.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        );
        Some(div().flex_none().h(r(height)).child(place.absolute().size_full()).into_any_element())
    }

    #[allow(clippy::too_many_arguments)]
    fn render_trailing(
        &self,
        item: &Rc<PaletteItem>,
        row_key: &str,
        index: usize,
        selected: bool,
        pinned: bool,
        can_reorder: bool,
        can_drag_file: bool,
        removable: bool,
        dragged: bool,
        t: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut trailing = div().relative().flex().flex_none().items_center().gap(r(8.)).ml(r(8.));
        // Row buttons belong to the selected row only (see `render_row`).
        let show_affordance = selected;
        let armed = selected && self.palette.read(cx).is_armed(&item.id);
        if let Some(prompt) = confirm_prompt(&item.id).filter(|_| armed) {
            trailing = trailing.child(row_hint(prompt, t.danger));
        } else if let Some(detail) = row_detail(item) {
            // The title gets the larger share of a narrow or zoomed window.
            let room = f32::from(window.viewport_size().width) / self.zoom(cx);
            let max = (room * 0.36).clamp(110., 260.);
            let detail = if is_path(detail) {
                // About 6 px a character: a short path fits without a measure.
                let fits = |text: &str| text.len() < 18 || text_width(text, 11.5, 400., window) <= max;
                fit_path(detail, fits)
            } else {
                detail.to_owned()
            };
            trailing = trailing.child(
                truncate(detail)
                    .max_w(r(max))
                    .text_size(r(11.5))
                    .line_height(relative(1.45))
                    .text_color(hsla(if selected { t.fg_secondary } else { t.fg_tertiary })),
            );
        }
        let square = |id: (&'static str, usize)| {
            div().id(id).flex().flex_none().items_center().justify_center().size(r(28.)).rounded(r(7.))
        };
        if can_reorder && (show_affordance || dragged) {
            let drag_item = item.clone();
            let key_item = item.clone();
            let grabbing = dragged;
            // Keyed by item, so focus follows the item when it moves.
            let key = gpui::ElementId::Name(format!("reorder-grip-{row_key}").into());
            let (hovered, hover) = transition::hover(&key, window, cx);
            let text = if hovered { t.fg } else if grabbing { t.accent_text } else { t.fg_tertiary };
            let text = transition::color(&key, "text", text, Timing::tw(100), window, cx);
            let background = if grabbing { t.accent_soft } else if hovered { t.surface_hover } else { TRANSPARENT };
            let background = transition::color(&key, "bg", background, Timing::tw(100), window, cx);
            trailing = trailing.child(
                focus::button(div().id(key), selected, t)
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(r(28.))
                    .rounded(r(7.))
                    .tooltip(title_tooltip(format!("Reorder {}", item.title), t.mode))
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        let direction = match event.keystroke.key.as_str() {
                            "up" => -1,
                            "down" => 1,
                            _ => return,
                        };
                        cx.stop_propagation();
                        this.move_item(&key_item, direction, cx);
                    }))
                    .map(|d| if grabbing { d.cursor_grabbing() } else { d.cursor_grab() })
                    .bg(hsla(background))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            // `preventDefault()` on pointerdown: the press does not move focus.
                            window.prevent_default();
                            cx.stop_propagation();
                            this.start_reorder_drag(drag_item.clone(), event.position, cx);
                        }),
                    )
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(icon("grip-vertical", 15., text))
                    .child(hover),
            );
        }
        let remove_button = |this: &Self, window: &mut Window, cx: &mut Context<Self>| {
            let id = item.id.clone();
            let app = this.app.clone();
            let key = gpui::ElementId::Name(format!("remove-{row_key}").into());
            let (hovered, hover) = transition::hover(&key, window, cx);
            let text = transition::color(&key, "text", if hovered { t.danger } else { t.fg_tertiary }, Timing::tw(150), window, cx);
            let background = transition::color(&key, "bg", if hovered { t.danger_soft } else { TRANSPARENT }, Timing::tw(150), window, cx);
            let button = transition::press(square(("remove-recent", index)), &key, true, window, cx);
            focus::button(button, selected, t)
                .tooltip(title_tooltip("Remove from Recent", t.mode))
                .bg(hsla(background))
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    let id = id.clone();
                    app.update(cx, |app, cx| app.remove_history(&id, cx));
                }))
                .child(icon("x", 15., text))
                .child(hover)
        };
        if item.app_id().is_some() && show_affordance {
            // Pin toggle: visible on the selected row; the two icons cross-fade (`.icon-swap`).
            let swap = window.use_keyed_state(gpui::ElementId::Name(format!("pin-swap-{row_key}").into()), cx, |_, _| {
                Tween::at(if pinned { 1.0 } else { 0.0 })
            });
            let target = if pinned { 1.0 } else { 0.0 };
            if swap.read(cx).target() != target {
                swap.update(cx, |s, _| s.set(target, motion_ms(motion::BASE_MS), motion::icon_swap));
            }
            let p = swap.read(cx).animate(window);
            let pin_item = item.clone();
            // `.press`: color, background-color, and scale.
            let key = gpui::ElementId::Name(format!("pin-{row_key}").into());
            let (hovered, hover) = transition::hover(&key, window, cx);
            let text = if hovered { t.fg } else { t.fg_tertiary };
            let text = transition::color(&key, "text", text, Timing::PRESS, window, cx);
            let background = if hovered { t.surface_active } else { TRANSPARENT };
            let background = transition::color(&key, "bg", background, Timing::PRESS, window, cx);
            let scaled = |name: &str, visible: f32| {
                let scale = 0.93 + 0.07 * visible;
                icon(name, 15., text).with_transformation(gpui::Transformation::scale(gpui::size(scale, scale)))
            };
            let button = transition::press(square(("pin-toggle", index)), &key, true, window, cx);
            trailing = trailing.child(
                focus::button(button, selected, t)
                    .tooltip(title_tooltip(format!("{} {}", if pinned { "Unpin" } else { "Pin" }, item.title), t.mode))
                    .bg(hsla(background))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.toggle_pin(&pin_item, window, cx);
                    }))
                    .child(
                        div()
                            .relative()
                            .size(r(15.))
                            .child(div().absolute().inset_0().opacity(p).child(scaled("pin-off", p)))
                            .child(div().absolute().inset_0().opacity(1.0 - p).child(scaled("pin", 1.0 - p))),
                    )
                    .child(hover),
            );
            if removable {
                trailing = trailing.child(remove_button(self, window, cx));
            }
        } else if removable && show_affordance {
            trailing = trailing.child(remove_button(self, window, cx));
        } else if is_clipboard_kind(&item.id) && selected {
            trailing = trailing.child(row_hint("Enter to copy", t.accent_text));
        } else if can_drag_file && (show_affordance || dragged) {
            let drag_item = item.clone();
            let key = gpui::ElementId::Name(format!("file-grip-{row_key}").into());
            let (hovered, hover) = transition::hover(&key, window, cx);
            let text = transition::color(&key, "text", if hovered { t.fg } else { t.fg_tertiary }, Timing::tw(100), window, cx);
            let background = transition::color(&key, "bg", if hovered { t.surface_hover } else { TRANSPARENT }, Timing::tw(100), window, cx);
            // The whole row drags; the grip shows that it does.
            trailing = trailing.child(
                focus::button(square(("file-grip", index)), selected, t)
                    .tooltip(title_tooltip(format!("Drag {} into another app", item.title), t.mode))
                    .cursor_grab()
                    .bg(hsla(background))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                            this.start_file_drag(drag_item.clone(), event.position, false, cx);
                        }),
                    )
                    .child(icon("grip-vertical", 14., text))
                    .child(hover),
            );
        }
        trailing.into_any_element()
    }

    /// A category drag handle (revealed on section header hover in the idle view).
    fn category_grip(&self, props: CategoryGripProps<'_>, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let CategoryGripProps { kind, id, label, header_group, dragging } = props;
        let drag_id = id.to_owned();
        let drag_label = label.to_owned();
        let header_group = header_group.to_owned();
        let prefix = if kind == CategoryKind::Section { "section-grip" } else { "group-grip" };
        focus::button(div().id(gpui::ElementId::Name(format!("{prefix}-{id}").into())), false, t)
            .group("category-grip")
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(r(24.))
            .rounded(r(6.))
            .opacity(if dragging { 1.0 } else { 0.0 })
            .group_hover(header_group, |s| s.opacity(1.0))
            .tooltip(title_tooltip(format!("Reorder {label}"), t.mode))
            .cursor_grab()
            .hover(|s| s.bg(hsla(t.surface_hover)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if !this.palette.read(cx).list_query().trim().is_empty() {
                        return;
                    }
                    window.prevent_default();
                    this.start_category_drag(kind, drag_id.clone(), drag_label.clone(), event.position, cx);
                }),
            )
            .child(icon("grip-vertical", 13., t.fg_quiet).group_hover("category-grip", |s| s.text_color(hsla(t.fg))))
            .into_any_element()
    }

    /// A collapsible header (Quick Access and app collections) with a rotating chevron.
    fn collapsible_header(
        &self,
        props: CollapsibleHeaderProps<'_>,
        window: &mut Window,
        cx: &mut App,
        on_toggle: impl Fn(&mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let CollapsibleHeaderProps { id, label, trailing_chevron, collapsed, label_color, hover_color } = props;
        let chevron = window.use_keyed_state(gpui::ElementId::Name(format!("chevron-{id}").into()), cx, |_, _| {
            Tween::at(if collapsed { 1.0 } else { 0.0 })
        });
        let target = if collapsed { 1.0 } else { 0.0 };
        if chevron.read(cx).target() != target {
            chevron.update(cx, |c, _| c.set(target, motion_ms(150), motion::ease_out_soft));
        }
        let turn = chevron.read(cx).animate(window);
        let group = format!("collapse-{id}");
        let (t, _) = theme(cx);
        let chevron_el = rotated(icon("chevron-down", 12., label_color), -std::f32::consts::FRAC_PI_2 * turn)
            .group_hover(group.clone(), |s| s.text_color(hsla(hover_color)));
        let text_el = truncate(label.to_owned());
        let button = focus::button(div().id(gpui::ElementId::Name(format!("collapse-{id}").into())), true, &t)
            .group(group)
            .flex()
            .w_full()
            .min_w_0()
            .items_center()
            .gap(r(4.))
            .rounded(r(6.))
            .text_size(r(12.))
            .font_weight(weight(600.))
            .line_height(relative(1.45))
            .text_color(hsla(label_color))
            .hover(|s| s.text_color(hsla(hover_color)))
            .on_click(move |_, window, cx| on_toggle(window, cx));
        if trailing_chevron {
            button.child(text_el).child(chevron_el).into_any_element()
        } else {
            button.child(chevron_el).child(text_el).into_any_element()
        }
    }

    fn render_results(&mut self, t: &Theme, zoom: f32, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette.read(cx);
        let sections = Rc::clone(&palette.sections);
        let selected = palette.selected;
        let query = palette.list_query().to_owned();
        let file_error = palette.file_error.clone();
        let sections_empty = sections.is_empty();
        let pinned_apps = self.app.read(cx).settings.pinned_apps.clone();
        let quick_collapsed_setting = self.app.read(cx).settings.quick_access_collapsed;
        let section_reorderable = query.trim().is_empty();
        let dragged_id = match &self.drag {
            DragState::Reorder(d) if d.active => reorder_item_id(&d.item),
            DragState::FileNative { item, .. } => Some(item.id.to_string()),
            _ => None,
        };
        let drop_target = match &self.drag {
            DragState::Reorder(d) if d.active => d.target_item_id.clone(),
            _ => None,
        };
        let category = match &self.drag {
            DragState::Category(d) => Some(d.clone()),
            _ => None,
        };

        let plan = RowPlan::new(&sections, file_error.is_some());
        let (culling, rows_seen) = {
            let mut targets = self.targets.borrow_mut();
            targets.rows.clear();
            targets.reorder.clear();
            targets.sections.clear();
            targets.groups.clear();
            targets.refresh_scheduled = false;
            let top = -f32::from(self.scroll.offset().y) / zoom;
            // Before the first frame the view is at most the window.
            let view = targets.viewport.map(|viewport| f32::from(viewport.size.height) / zoom);
            let height = view.unwrap_or(f32::from(window.viewport_size().height) / zoom);
            let seen = view.map(|_| {
                let half = height * 0.5;
                (plan.rows_between(top, top + height), plan.rows_between(top - half, top + height + half))
            });
            (RowCulling::new(&plan, top, height), seen)
        };
        // Previews load for the rows in view.
        if let Some((shown, ahead)) = rows_seen {
            self.palette.update(cx, |palette, cx| palette.show_rows(shown, ahead, cx));
        }
        let targets = self.targets.clone();
        let painted_scroll = self.scroll.clone();
        let palette_state = self.palette.clone();
        // The scroll container carries Chromium's wheel line (100/3 px); the
        // content resets the line height (gfx::CHROMIUM_LINE_PX).
        let viewport = div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let offset = painted_scroll.offset();
                        {
                            let mut targets = targets.borrow_mut();
                            targets.viewport = Some(bounds);
                            targets.painted_offset = offset;
                        }
                        // Within one screen of the end: ask for the next page of files.
                        let max = painted_scroll.max_offset().height;
                        if max > px(0.) && max + offset.y <= bounds.size.height {
                            palette_state.update(cx, |palette, cx| palette.load_more_files(cx));
                        }
                    },
                    |_, _, _, _| {},
                )
                    .absolute()
                    .size_full(),
            );
        let scroll = div()
            .id("prism-results")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .key_context("PaletteResults")
            .line_height(px(crate::gfx::SCROLL_LINE_PX));
        let list_inset = FRAME_INSET - RESULT_ROW_INSET;
        let header_inset = RESULT_ROW_INSET;
        let mut list = div()
            .flex()
            .flex_col()
            .line_height(relative(1.45))
            .px(r(list_inset))
            .pb(r(LIST_BOTTOM));

        if let Some(error) = file_error.clone().filter(|_| !sections_empty) {
            list = list.child(self.file_error_notice(&error, t, window, cx));
        }
        if sections_empty {
            list = list.size_full().child(self.empty_state(t, window, cx));
            return viewport
                .child(scroll.child(list))
                .child(crate::gfx::wheel_scroll_layer(self.scroll.clone(), self.wheel.clone(), t.scroll))
                .into_any_element();
        }

        let mut flat = 0usize;
        for section in sections.iter() {
            let section_drop = category
                .as_ref()
                .is_some_and(|c| c.active && c.kind == CategoryKind::Section && c.target_id.as_deref() == Some(&section.id));
            let section_dragging = category
                .as_ref()
                .is_some_and(|c| c.active && c.kind == CategoryKind::Section && c.id == section.id);
            let targets = self.targets.clone();
            let section_target = section_reorderable.then(|| section.id.to_string());
            let mut block = div()
                .id(gpui::ElementId::Name(format!("section-{}", section.id).into()))
                .relative()
                .flex()
                .flex_col()
                .when(section_drop, |d| d.rounded(r(14.)).bg(hsla(fade(t.accent, 8.0))).child(drop_ring(t)))
                .when(section_dragging, |d| d.opacity(0.45))
                .child(
                    canvas(
                        move |bounds, _, _| {
                            if let Some(id) = &section_target {
                                targets.borrow_mut().sections.push((id.clone(), bounds));
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                );

            // Header: every section label aligns on the shared 20 px icon guide.
            let header_group = format!("section-hdr-{}", section.id);
            if section.collapsible == Some(true) {
                let app = self.app.clone();
                let header = self.collapsible_header(
                    CollapsibleHeaderProps {
                        id: &section.id,
                        label: &section.label,
                        trailing_chevron: true,
                        collapsed: section.collapsed == Some(true),
                        label_color: t.fg_tertiary,
                        hover_color: t.fg,
                    },
                    window,
                    cx,
                    move |_, cx| {
                        app.update(cx, |app, cx| {
                            app.update_settings(cx, |s| s.quick_access_collapsed = !quick_collapsed_setting)
                        })
                    },
                );
                block = block.child(
                    div()
                        .group(header_group.clone())
                        .flex()
                        .items_center()
                        .gap(r(4.))
                        .px(r(header_inset))
                        .pb(r(2.))
                        .pt(r(10.))
                        .min_h(r(SECTION_HEADER_HEIGHT))
                        .child(div().flex_1().min_w_0().child(header))
                        .when(section_reorderable, |d| {
                            d.child(self.category_grip(
                                CategoryGripProps {
                                    kind: CategoryKind::Section,
                                    id: &section.id,
                                    label: &section.label,
                                    header_group: &header_group,
                                    dragging: section_dragging,
                                },
                                t,
                                cx,
                            ))
                        }),
                );
            } else {
                block = block.child(
                    div()
                        .group(header_group.clone())
                        .flex()
                        .items_center()
                        .gap(r(4.))
                        .px(r(header_inset))
                        .pb(r(2.))
                        .pt(r(10.))
                        .min_h(r(SECTION_HEADER_HEIGHT))
                        .child(div().flex_1().min_w_0().child(section_label(&section.label, t)))
                        .when(section_reorderable, |d| {
                            d.child(self.category_grip(
                                CategoryGripProps {
                                    kind: CategoryKind::Section,
                                    id: &section.id,
                                    label: &section.label,
                                    header_group: &header_group,
                                    dragging: section_dragging,
                                },
                                t,
                                cx,
                            ))
                        }),
                );
            }

            // App collections inside the Apps section.
            let groups = section.groups.as_deref().unwrap_or_default();
            let groups_present = !groups.is_empty();
            for (group_index, group) in groups.iter().enumerate() {
                let group_drop = category.as_ref().is_some_and(|c| {
                    c.active && c.kind == CategoryKind::Group && c.target_id.as_deref() == Some(&group.group_id)
                });
                let group_dragging = category
                    .as_ref()
                    .is_some_and(|c| c.active && c.kind == CategoryKind::Group && c.id == group.group_id);
                let targets = self.targets.clone();
                let group_target = section_reorderable.then(|| group.group_id.to_string());
                let group_id = group.group_id.clone();
                let this = cx.entity().downgrade();
                let group_hdr = format!("group-hdr-{}", group.id);
                let header = self.collapsible_header(
                    CollapsibleHeaderProps {
                        id: &group.id,
                        label: &group.label,
                        trailing_chevron: false,
                        collapsed: group.collapsed,
                        label_color: t.fg_secondary,
                        hover_color: t.fg,
                    },
                    window,
                    cx,
                    move |_, cx| {
                        let _ = this.update(cx, |this, cx| this.toggle_app_group(&group_id, cx));
                    },
                );
                let mut group_block = div()
                    .relative()
                    .flex()
                    .flex_col()
                    .when(group_index > 0, |d| d.mt(r(4.)).border_t_1().border_color(hsla(t.line)).pt(r(4.)))
                    .when(group_drop, |d| d.rounded(r(12.)).bg(hsla(fade(t.accent, 8.0))).child(drop_ring(t)))
                    .when(group_dragging, |d| d.opacity(0.45))
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                if let Some(id) = &group_target {
                                    targets.borrow_mut().groups.push((id.clone(), bounds));
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .child(
                        div()
                            .group(group_hdr.clone())
                            .flex()
                            .items_center()
                            .gap(r(4.))
                            .px(r(header_inset))
                            .pb(r(2.))
                            .pt(r(4.))
                            .min_h(r(GROUP_HEADER_HEIGHT))
                            .child(div().flex_1().min_w_0().child(header))
                            .when(section_reorderable, |d| {
                                d.child(self.category_grip(
                                    CategoryGripProps {
                                        kind: CategoryKind::Group,
                                        id: &group.group_id,
                                        label: &group.label,
                                        header_group: &group_hdr,
                                        dragging: group_dragging,
                                    },
                                    t,
                                    cx,
                                ))
                            }),
                    );
                let mut rows = div().flex().flex_col();
                let mut hidden = flat..flat;
                for item in &group.items {
                    let index = flat;
                    flat += 1;
                    if culling.hides(index) && dragged_id.as_deref() != Some(item.id.as_ref()) {
                        hidden.end = flat;
                        continue;
                    }
                    rows = rows.children(self.hidden_rows(hidden, zoom, cx));
                    hidden = flat..flat;
                    let flags = RowFlags {
                        index,
                        selected: selected == index,
                        pinned: item.app_id().is_some_and(|id| pinned_apps.iter().any(|pinned| *id == *pinned)),
                        reorderable: false,
                        removable: false,
                        dragged: dragged_id.as_deref() == Some(item.id.as_ref()),
                        drop_target: false,
                    };
                    rows = rows.child(self.render_row(item, &group.id, flags, t, zoom, window, cx));
                }
                rows = rows.children(self.hidden_rows(hidden, zoom, cx));
                group_block = group_block.child(rows);
                block = block.child(group_block);
            }
            if groups_present && !section.items.is_empty() {
                block = block.child(
                    div()
                        .mt(r(8.))
                        .flex()
                        .items_center()
                        .gap(r(8.))
                        .px(r(RESULT_ROW_INSET))
                        .pb(r(4.))
                        .pt(r(8.))
                        .text_size(r(11.))
                        .font_weight(weight(600.))
                        .line_height(relative(1.45))
                        .text_color(hsla(t.fg_tertiary))
                        .child(div().h(px(1.)).flex_1().bg(hsla(t.line)))
                        .child("Other apps")
                        .child(div().h(px(1.)).flex_1().bg(hsla(t.line))),
                );
            }
            let reorderable = section.id == "pinned" || section.id == "quick";
            let removable = section.id == "recent";
            let mut rows = div().flex().flex_col();
            let mut hidden = flat..flat;
            for item in &section.items {
                let index = flat;
                flat += 1;
                // Reorder targets come from built rows; a file drag keeps its row.
                if !reorderable && culling.hides(index) && dragged_id.as_deref() != Some(item.id.as_ref()) {
                    hidden.end = flat;
                    continue;
                }
                rows = rows.children(self.hidden_rows(hidden, zoom, cx));
                hidden = flat..flat;
                let item_reorder_id = reorder_item_id(item);
                let can_reorder = reorderable && item_reorder_id.is_some();
                let can_drag_file = !can_reorder && item.shell_target().is_some();
                let flags = RowFlags {
                    index,
                    selected: selected == index,
                    pinned: item.app_id().is_some_and(|id| pinned_apps.iter().any(|pinned| *id == *pinned)),
                    reorderable,
                    removable,
                    dragged: (can_reorder && dragged_id.is_some() && dragged_id == item_reorder_id)
                        || (can_drag_file && dragged_id.as_deref() == Some(item.id.as_ref())),
                    drop_target: can_reorder && drop_target.is_some() && drop_target == item_reorder_id,
                };
                rows = rows.child(self.render_row(item, &section.id, flags, t, zoom, window, cx));
            }
            rows = rows.children(self.hidden_rows(hidden, zoom, cx));
            block = block.child(rows);
            list = list.child(block);
        }
        viewport
            .child(scroll.child(list))
            .child(crate::gfx::wheel_scroll_layer(self.scroll.clone(), self.wheel.clone(), t.scroll))
            .into_any_element()
    }

    fn file_error_notice(&self, error: &FileSearchError, t: &Theme, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let index_failed = error.kind == FileSearchErrorKind::IndexQuery;
        let palette = self.palette.clone();
        // `.press`: the scale (the button has no color change).
        let key = gpui::ElementId::Name("file-error-action".into());
        let action = transition::press(div().id(key.clone()), &key, true, window, cx);
        div()
            .mx(r(10.))
            .mt(r(8.))
            .flex()
            .items_center()
            .justify_between()
            .gap(r(12.))
            .min_h(r(44.))
            .rounded(r(10.))
            .bg(hsla(t.danger_soft))
            .px(r(12.))
            .text_color(hsla(t.danger))
            .child(
                truncate(if index_failed { "File index search failed." } else { "Prism cannot read this folder." })
                    .text_size(r(11.5))
                    .line_height(relative(1.45)),
            )
            .child(
                action
                    .flex()
                    .flex_none()
                    .items_center()
                    .min_h(r(44.))
                    .px(r(8.))
                    .text_size(r(11.5))
                    .font_weight(weight(600.))
                    .line_height(relative(1.45))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        palette.update(cx, |p, cx| if index_failed { p.rebuild_index(cx) } else { p.retry_file_search(cx) })
                    }))
                    .child(if index_failed { "Rebuild index" } else { "Retry" }),
            )
            .into_any_element()
    }

    fn empty_state(&self, t: &Theme, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette.read(cx);
        let query = palette.list_query().to_owned();
        let loading = if query.is_empty() { !palette.apps_loaded } else { palette.files_busy() };
        let show_loading = loading && self.announce_loading;
        if loading && !show_loading && !query.is_empty() {
            // Results are due in a moment: an empty list, not the idle copy.
            return div().flex_1().size_full().into_any_element();
        }
        let path_browsing = palette.path_browsing();
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum EmptyError {
            DirectoryAccess,
            IndexQuery,
            Apps,
        }
        let error_kind = if !query.is_empty() {
            palette.file_error.as_ref().map(|e| match e.kind {
                FileSearchErrorKind::DirectoryAccess => EmptyError::DirectoryAccess,
                FileSearchErrorKind::IndexQuery => EmptyError::IndexQuery,
            })
        } else if palette.apps_error {
            Some(EmptyError::Apps)
        } else {
            None
        };
        let title_style = |d: gpui::Div| {
            d.text_size(r(13.5)).font_weight(weight(500.)).line_height(relative(1.45)).text_color(hsla(t.fg_secondary))
        };
        let body_style = |d: gpui::Div| {
            d.max_w(r(260.)).text_size(r(12.)).line_height(relative(1.625)).text_color(hsla(t.fg_tertiary)).text_center()
        };
        let mut cell = div()
            .flex()
            .flex_col()
            .size_full()
            .items_center()
            .justify_center()
            .gap(r(10.))
            .text_center()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(r(56.))
                    .rounded(r(20.))
                    .bg(hsla(if error_kind.is_some() { t.danger_soft } else { t.surface }))
                    .child(if error_kind.is_some() {
                        icon("circle-alert", 24., t.danger)
                    } else {
                        crate::gfx::icon_stroke("search", 1.75, 24., t.fg_tertiary)
                    }),
            );
        if let Some(kind) = error_kind {
            let (title, body) = match kind {
                EmptyError::DirectoryAccess => (
                    "This folder cannot be read",
                    "Check that the folder still exists and that Prism has permission to open it.",
                ),
                EmptyError::IndexQuery => (
                    "File search is unavailable",
                    "Prism couldn't query the local file catalog. Rebuild the index, then search again.",
                ),
                EmptyError::Apps => {
                    ("Apps couldn't be loaded", "The app index failed to scan. Retry now, or keep searching local files.")
                }
            };
            let palette_entity = self.palette.clone();
            // `.press`: color, background-color, and scale.
            let key = gpui::ElementId::Name("empty-state-action".into());
            let (hovered, hover) = transition::hover(&key, window, cx);
            let text = transition::color(&key, "text", if hovered { t.fg } else { t.fg_secondary }, Timing::PRESS, window, cx);
            let background = transition::color(&key, "bg", if hovered { t.surface_hover } else { t.surface }, Timing::PRESS, window, cx);
            let action = transition::press(div().id(key.clone()), &key, true, window, cx);
            cell = cell
                .child(title_style(div()).child(title))
                .child(body_style(div()).child(body))
                .child(
                    action
                        .mt(r(4.))
                        .flex()
                        .items_center()
                        .gap(r(6.))
                        .min_h(r(34.))
                        .rounded(r(10.))
                        .bg(hsla(background))
                        .px(r(12.))
                        .text_size(r(12.))
                        .font_weight(weight(500.))
                        .line_height(relative(1.45))
                        .text_color(hsla(text))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            palette_entity.update(cx, |p, cx| match kind {
                                EmptyError::DirectoryAccess => p.retry_file_search(cx),
                                EmptyError::IndexQuery => p.rebuild_index(cx),
                                EmptyError::Apps => p.refresh_apps(cx),
                            })
                        }))
                        .child(icon(if kind == EmptyError::IndexQuery { "folder-sync" } else { "refresh-cw" }, 14., text))
                        .child(if kind == EmptyError::IndexQuery { "Rebuild index" } else { "Retry" })
                        .child(hover),
                );
        } else {
            let (title, body) = if show_loading {
                if query.is_empty() {
                    ("Preparing Prism\u{2026}", "Loading quick access and installed applications")
                } else {
                    ("Searching local files\u{2026}", "The first file index finishes in the background")
                }
            } else if path_browsing {
                ("Nothing here", "This folder is empty, or nothing in it matches what you typed")
            } else {
                ("Start typing to search", "Find apps, files, folders and settings, or work out 12 \u{00D7} 8")
            };
            cell = cell
                .child(title_style(div()).child(title))
                .child(body_style(div()).child(body));
        }
        div().flex_1().size_full().child(cell).into_any_element()
    }

    fn render_previews(&self, t: &Theme, zoom: f32, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let viewport = window.viewport_size();
        let clamp = |value: f32, min: f32, max: f32| value.min(max.max(min)).max(min);
        let (vw, vh) = (f32::from(viewport.width), f32::from(viewport.height));
        // ReorderDragPreview: left of the pointer, clamped 8px inside the window.
        let reorder = match (&self.drag, &self.leaving_preview) {
            (DragState::Reorder(drag), _) if drag.active => Some((drag.clone(), None)),
            (_, Some((drag, since))) => Some((drag.clone(), Some(*since))),
            _ => None,
        };
        if let Some((drag, leaving)) = reorder {
            let (w, h) = (232.0 * zoom, 54.0 * zoom);
            let x = clamp(f32::from(drag.pos.x) - w - 14.0 * zoom, 8.0 * zoom, vw - w - 8.0 * zoom);
            let y = clamp(f32::from(drag.pos.y) - h / 2.0, 8.0 * zoom, vh - h - 8.0 * zoom);
            // reorder-drag-pickup (120 ms) and reorder-drag-out (110 ms).
            let (opacity, scale) = preview_motion(drag.picked_at, leaving, window);
            let item = drag.item.clone();
            return Some(
                div()
                    .scale(scale)
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(r(232.))
                    .flex()
                    .items_center()
                    .gap(r(10.))
                    .py(r(7.))
                    .px(r(9.))
                    .rounded(r(14.))
                    .bg(hsla(Rgba { a: 1.0, ..t.bg_raised }))
                    .shadow(zoomed(vec![shadow(0., 8., 22., 0., t.shade(0.34))], zoom))
                    .opacity(opacity)
                    .child(crate::components::ui::inset_top_highlight(t.preview_hi(), 14.))
                    .child(row_icon(&item.icon, RESULT_ICON_SIZE, t, zoom, window, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                truncate(item.title.clone())
                                    .text_size(r(13.5))
                                    .line_height(relative(1.25))
                                    .font_weight(weight(600.))
                                    .text_color(hsla(t.fg)),
                            )
                            .child(
                                truncate(item.subtitle.clone().unwrap_or_else(|| "Application".into()))
                                    .mt(r(3.))
                                    .text_size(r(11.5))
                                    .line_height(relative(1.25))
                                    .text_color(hsla(t.fg_tertiary)),
                            ),
                    )
                    .child(icon("grip-vertical", 16., t.accent_text))
                    .into_any_element(),
            );
        }
        let DragState::Category(drag) = &self.drag else { return None };
        if !drag.active {
            return None;
        }
        let (w, h) = (208.0 * zoom, 48.0 * zoom);
        let x = clamp(f32::from(drag.pos.x) + 14.0 * zoom, 8.0 * zoom, vw - w - 8.0 * zoom);
        let y = clamp(f32::from(drag.pos.y) - h / 2.0, 8.0 * zoom, vh - h - 8.0 * zoom);
        // `.category-drag-preview` has no exit animation: it unmounts on drop.
        let (opacity, scale) = preview_motion(drag.picked_at, None, window);
        Some(
            div()
                .scale(scale)
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(r(208.))
                .min_h(r(48.))
                .flex()
                .items_center()
                .gap(r(10.))
                .py(r(7.))
                .px(r(9.))
                .rounded(r(10.))
                .bg(hsla(Rgba { a: 1.0, ..t.bg_raised }))
                .shadow(zoomed(vec![shadow(0., 8., 22., 0., t.shade(0.34))], zoom))
                .opacity(opacity)
                // `inset 0 1px 0 fg 10%` over `inset 0 0 0 1px accent 22%`: overlays, no layout border.
                .child(ring(div().absolute().inset_0().rounded(r(10.)), fade(t.accent, 22.0)))
                .child(crate::components::ui::inset_top_highlight(t.preview_hi(), 10.))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .size(r(32.))
                        .rounded(r(8.))
                        .bg(hsla(t.accent_soft))
                        .child(icon("grip-vertical", 16., t.accent_text)),
                )
                .child(
                    div()
                        .min_w_0()
                        .child(
                            truncate(drag.label.clone())
                                .text_size(r(12.))
                                .font_weight(weight(600.))
                                .line_height(relative(1.45))
                                .text_color(hsla(t.fg)),
                        )
                        .child(
                            div()
                                .mt(r(2.))
                                .text_size(r(10.5))
                                .line_height(relative(1.45))
                                .text_color(hsla(t.fg_tertiary))
                                .child(if drag.kind == CategoryKind::Section { "Section" } else { "App collection" }),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_footer(&self, t: &Theme, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette.read(cx);
        let apps_loaded = palette.apps_loaded;
        let apps_error = palette.apps_error;
        let file_indexing = palette.file_indexing;
        let query_empty = palette.query.is_empty();
        let indexing_title = if palette.volumes.is_empty() {
            "Indexing file catalog...".to_owned()
        } else {
            palette
                .volumes
                .iter()
                .map(|v| {
                    format!(
                        "{}: {} ({} items)",
                        v.drive,
                        v.state.as_str(),
                        crate::lib::emoji::format_count(v.indexed_count)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let verb = palette.flat_items.get(palette.selected).map(|item| enter_verb(item));
        let status_shown = (!apps_loaded && query_empty) || (file_indexing && apps_loaded) || (apps_error && query_empty);
        // The hints give way to the buttons when the window is narrow or zoomed.
        let room = f32::from(window.viewport_size().width) / self.zoom(cx)
            - if status_shown { 116. } else { 0. }
            - if self.update_control.read(cx).is_labeled() { 80. } else { 0. };
        let hint = |keys: &[&str], label: &'static str| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(r(6.))
                .children(keys.iter().map(|key| kbd(key, t)))
                .child(label)
        };
        let hints = div()
            .flex()
            .min_w_0()
            .overflow_hidden()
            .items_center()
            .gap(r(14.))
            .text_size(r(11.))
            .line_height(relative(1.45))
            .text_color(hsla(t.fg_tertiary))
            .when_some(verb, |d, verb| d.child(hint(&["\u{21B5}"], verb)))
            .when(room >= 330., |d| d.child(hint(&["esc"], if query_empty { "close" } else { "clear" })))
            .when(room >= 440. && verb.is_some(), |d| d.child(hint(&["\u{2191}", "\u{2193}"], "navigate")));
        let palette_entity = self.palette.clone();
        let palette_entity2 = self.palette.clone();
        let spinner = |label: &'static str| {
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap(r(6.))
                .text_size(r(11.))
                .line_height(relative(1.45))
                .text_color(hsla(t.fg_quiet))
                .child(crate::gfx::spinning_icon("refresh-cw", 12., t.fg_quiet))
                .child(truncate(label))
        };
        div()
            .relative()
            .flex()
            .flex_none()
            .h(r(44.))
            .items_center()
            .justify_between()
            .gap_x(r(12.))
            .px(r(FRAME_INSET))
            .border_t_1()
            .border_color(hsla(t.footer_line()))
            .bg(gpui::linear_gradient(
                180.,
                gpui::linear_color_stop(hsla(crate::theme::TRANSPARENT), 0.0),
                gpui::linear_color_stop(hsla(crate::theme::black(0.06)), 1.0),
            ))
            // `inset 0 1px 0 rgb(255 255 255 / .012)`: inside the 1px top border.
            .child(crate::components::ui::inset_top_highlight(white(0.012), 0.))
            .child(hints)
            .child({
                let status = |d: gpui::Div| {
                    d.when(!apps_loaded && query_empty, |d| d.child(spinner("indexing apps")))
                        .when(file_indexing && apps_loaded, |d| {
                            d.child(spinner("indexing files").id("file-indexing").tooltip(title_tooltip(indexing_title.clone(), t.mode)))
                        })
                        .when(apps_error && query_empty, |d| {
                            d.child(
                                div()
                                    .text_size(r(11.))
                                    .line_height(relative(1.45))
                                    .text_color(hsla(t.danger))
                                    .child("apps failed to load"),
                            )
                        })
                };
                let rebuild = icon_button(
                    "rebuild-index",
                    IconButtonProps {
                        label: "Rebuild file index",
                        icon_name: "folder-sync",
                        icon_size: 14.,
                        active: false,
                        disabled: file_indexing,
                        focus: None,
                    },
                    t,
                    move |_, cx| palette_entity.update(cx, |p, cx| p.rebuild_index(cx)),
                    window,
                    cx,
                );
                let refresh = icon_button(
                    "refresh-apps",
                    IconButtonProps {
                        label: "Refresh applications and Windows tools",
                        icon_name: "refresh-cw",
                        icon_size: 14.,
                        active: false,
                        disabled: !apps_loaded,
                        focus: None,
                    },
                    t,
                    move |_, cx| palette_entity2.update(cx, |p, cx| p.refresh_apps(cx)),
                    window,
                    cx,
                );
                // `ms-auto` is redundant beside `justify-between`, and taffy
                // ends an auto-margin item one gap short of the edge.
                let right = div().flex().flex_none().items_center().justify_end().gap(r(6.));
                status(right.child(self.update_control.clone()))
                    .child(rebuild)
                    .child(refresh)
                    .child(self.power_menu.clone())
            })
            .into_any_element()
    }
}

/// `.section-category-drop`: `inset 0 0 0 1px accent 42%`. An overlay, because a
/// layout border would move the content and grow the block by 2px.
struct CollapsibleHeaderProps<'a> {
    id: &'a str,
    label: &'a str,
    trailing_chevron: bool,
    collapsed: bool,
    label_color: Rgba,
    hover_color: Rgba,
}

fn drop_ring(t: &Theme) -> gpui::Div {
    ring(div().absolute().inset_0().rounded(r(14.)), fade(t.accent, 42.0))
}

/// A short instruction at the right end of the selected row.
fn row_hint(text: &'static str, color: Rgba) -> gpui::Div {
    tabular_nums(div())
        .flex_none()
        .text_size(r(12.))
        .font_weight(weight(600.))
        .line_height(relative(1.45))
        .text_color(hsla(color))
        .child(text)
}

impl Render for Palette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (t, zoom) = theme(cx);
        if std::mem::take(&mut self.reveal_pending) {
            self.reveal_selected(cx);
        }
        focus::reveal_focused(&self.scroll, "PaletteResults", &mut self.revealed, window, cx);
        let shortcut = display_shortcut(&self.app.read(cx).settings.shortcut);
        let settings_open = self.app.read(cx).open_settings;
        let app = self.app.clone();
        let has_text = !self.input.read(cx).text().is_empty();
        let narrow = f32::from(window.viewport_size().width) / zoom < 440.;
        self.input.update(cx, |input, cx| {
            input.set_placeholder(if narrow { "Search\u{2026}" } else { SEARCH_PLACEHOLDER }, cx)
        });
        let clear = {
            let (palette, input) = (self.palette.clone(), self.input.clone());
            move |window: &mut Window, cx: &mut App| {
                palette.update(cx, |p, cx| p.set_query("", cx));
                input.read(cx).focus(window);
            }
        };
        let search = render_search_input(
            SearchInputProps { input: &self.input, shortcut, settings_open, has_text },
            &t,
            zoom,
            window,
            cx,
            clear,
            move |_, cx| {
                app.update(cx, |app, cx| {
                    let open = !app.open_settings;
                    app.set_open_settings(open, cx)
                })
            },
        );
        let results = self.render_results(&t, zoom, window, cx);
        let footer = self.render_footer(&t, window, cx);
        let previews = self.render_previews(&t, zoom, window, cx);

        // Window-level pointer listeners while a drag owns the pointer (A6).
        let listeners = (!self.drag.is_idle()).then(|| {
            let weak = cx.weak_entity();
            canvas(
                |_, _, _| (),
                move |_, _, window, _| {
                    let w = weak.clone();
                    window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture {
                            let _ = w.update(cx, |this, cx| {
                                // A tap can end before these listeners exist. A
                                // move with no button down is not a drag.
                                if e.dragging() || this.drag.is_native() {
                                    this.pointer_move(e.position, window, cx)
                                } else {
                                    this.cancel_drags(cx)
                                }
                            });
                        }
                    });
                    let w = weak.clone();
                    window.on_mouse_event(move |e: &MouseUpEvent, phase, window, cx| {
                        if phase == DispatchPhase::Capture && e.button == MouseButton::Left {
                            let _ = w.update(cx, |this, cx| {
                                let file_item = match &this.drag {
                                    DragState::FilePending(d) if !d.from_row => Some(d.item.clone()),
                                    _ => None,
                                };
                                let dragged = this.pointer_up(window, cx);
                                // Suppress only the click synthesized from this mouse-up; clear on next frame
                                // so a grip or category drag can never swallow a later normal row click.
                                this.suppress_click = dragged;
                                if dragged {
                                    let clear = w.clone();
                                    window.on_next_frame(move |_, cx| {
                                        let _ = clear.update(cx, |this, _| this.suppress_click = false);
                                    });
                                }
                                // A press on the file grip that never became a drag opens the item.
                                if !dragged && let Some(item) = file_item {
                                    this.palette.update(cx, |p, cx| p.run_item(item, cx));
                                }
                            });
                        }
                    });
                },
            )
            .absolute()
            .size_full()
        });

        let menu = self.result_menu.clone();
        div()
            .id("palette-shell")
            .key_context("Palette")
            .on_key_down(cx.listener(Self::on_search_key))
            // A press on a row, a header, or empty space keeps the keyboard in
            // the search field. A press on a button already moved the focus.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if !window.default_prevented() {
                        window.prevent_default();
                        this.input.update(cx, |input, _| input.wake());
                        this.input.read(cx).focus(window);
                    }
                }),
            )
            .on_scroll_wheel(|_: &ScrollWheelEvent, _, _| {})
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .child(search)
            .child(results)
            // Deferred: the menu paints and hit-tests above the footer, which
            // comes later in the tree.
            .children(menu.map(deferred))
            .children(previews)
            .child(footer)
            .children(listeners)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::palette::sections::AppGroupSection;
    use crate::lib::types::{PaletteIcon, RowAction};

    fn rows(count: usize) -> Vec<Rc<PaletteItem>> {
        let row = |index: usize| {
            PaletteItem::new(index.to_string(), "Row", PaletteIcon::Emoji { char: String::new() }, RowAction::None)
        };
        (0..count).map(|index| Rc::new(row(index))).collect()
    }

    fn section(groups: &[usize], items: usize) -> Section {
        let group = |count: &usize| AppGroupSection {
            group_id: "g".into(),
            id: "g".into(),
            label: "Group".into(),
            items: rows(*count),
            collapsed: false,
        };
        Section {
            id: "apps".into(),
            label: "Apps".into(),
            items: rows(items),
            collapsible: None,
            collapsed: None,
            groups: (!groups.is_empty()).then(|| groups.iter().map(group).collect()),
        }
    }

    #[test]
    fn the_plan_places_each_row_below_its_headers() {
        let plan = RowPlan::new(&[section(&[], 2), section(&[1, 2], 1)], false);
        let second = 36. + 2. * 46. + 36.;
        let other_apps = second + 30. + 46. + 39. + 2. * 46. + 20. + 11. * 1.45;
        assert_eq!(plan.tops, [36., 82., second + 30., second + 30. + 46. + 39., second + 30. + 2. * 46. + 39., other_apps]);
        assert_eq!(plan.height, other_apps + 46. + 8.);
        assert_eq!(RowPlan::new(&[section(&[], 1)], true).tops, [52. + 36.]);
    }

    #[test]
    fn a_frame_builds_the_rows_in_view_and_two_around_it() {
        let plan = RowPlan::new(&[section(&[], 400)], false);
        // Rows of 46 px from y 36. Scrolled to 460, 460 px tall: rows 9 to 19 show.
        assert_eq!(plan.rows_between(460., 920.), 9..20);
        let culling = RowCulling::new(&plan, 460., 460.);
        let built: Vec<usize> = (0..400).filter(|&index| !culling.hides(index)).collect();
        assert_eq!(built, (7..22).collect::<Vec<_>>());
        // At the top.
        assert_eq!(plan.rows_between(0., 460.), 0..10);
        // The offset of a long list that got short: the rows where it ends up.
        let short = RowPlan::new(&[section(&[], 20)], false);
        let culling = RowCulling::new(&short, 9_000., 460.);
        assert!(!culling.hides(19) && culling.hides(0));
        // A list without rows, and one that is shorter than the view.
        assert_eq!(RowPlan::new(&[], false).rows_between(0., 460.), 0..0);
        let culling = RowCulling::new(&RowPlan::new(&[section(&[], 3)], false), 0., 460.);
        assert!((0..3).all(|index| !culling.hides(index)));
    }
}
