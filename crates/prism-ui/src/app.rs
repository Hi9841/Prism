//! The root launcher view: open/close lifecycle, global zoom keys, and the shell container.

use std::time::Duration;

use gpui::{
    AnyElement, Context, DispatchPhase, Entity, Keystroke, ParentElement, Render, ScrollDelta, ScrollWheelEvent,
    Styled, Subscription, Task, Timer, Window, canvas, div, prelude::*, px, relative,
};

use crate::components::settings_sheet::SettingsSheet;
use crate::components::toast::render_toast_stack;
use crate::features::palette::view::Palette;
use crate::gfx::r;
use crate::lib::bridge::{self, BackendEvent};
use crate::state::app::{AppState, app_state, theme};
use crate::state::palette::{PaletteState, palette_state};
use crate::theme::{Theme, fade, hsla, white};

const PX_PER_WHEEL_LINE: f32 = 100.0 / 3.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LauncherPhase {
    Hidden,
    Preparing,
    Visible,
}

pub struct Launcher {
    app: Entity<AppState>,
    palette_state: Entity<PaletteState>,
    palette: Entity<Palette>,
    settings: Entity<SettingsSheet>,
    phase: LauncherPhase,
    blur_check: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Launcher {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let app = app_state(cx);
        let palette_state = palette_state(cx);
        let palette = cx.new(|cx| Palette::new(window, cx));
        let settings = cx.new(|cx| SettingsSheet::new(window, cx));
        let hub = bridge::event_hub(cx);
        let hub_sub = cx.subscribe_in(&hub, window, |this, _, event: &BackendEvent, window, cx| match event {
            BackendEvent::Toggle { open } => this.on_toggle(*open, window, cx),
            BackendEvent::WindowFocused(focused) => this.on_window_focused(*focused, window, cx),
            BackendEvent::CloseRequested => this.hide(true, cx),
            _ => {}
        });
        let app_obs = cx.observe(&app, |_, _, cx| cx.notify());
        let activation = cx.observe_window_activation(window, |_, window, cx| {
            let active = window.is_window_active();
            bridge::shell(cx).window_activation_changed(active, cx);
            bridge::emit_event(BackendEvent::WindowFocused(active), cx);
        });
        let weak = cx.weak_entity();
        let intercept = cx.intercept_keystrokes(move |event, _window, cx| {
            let handled = weak.update(cx, |this, cx| this.zoom_key(&event.keystroke, cx)).unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        });
        let mut this = Self {
            app,
            palette_state,
            palette,
            settings,
            phase: LauncherPhase::Hidden,
            blur_check: None,
            _subscriptions: vec![hub_sub, app_obs, activation, intercept],
        };
        if bridge::shell(cx).is_window_visible(cx) {
            this.phase = LauncherPhase::Preparing;
            this.present(window, cx);
        }
        this
    }

    fn zoom_key(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> bool {
        if !self.app.read(cx).ready {
            return false;
        }
        if self.palette.read(cx).input.read(cx).is_composing() {
            return false;
        }
        let m = keystroke.modifiers;
        if !m.control || m.alt || m.platform {
            return false;
        }
        let direction = match keystroke.key.as_str() {
            "up" | "+" | "=" => Some(1),
            "down" | "-" | "_" => Some(-1),
            _ => None,
        };
        if keystroke.key == "0" {
            self.app.update(cx, |app, cx| app.reset_view_zoom(cx));
            true
        } else if let Some(direction) = direction {
            self.app.update(cx, |app, cx| app.change_view_zoom(direction, cx));
            true
        } else {
            false
        }
    }

    fn hide(&mut self, hide_window: bool, cx: &mut Context<Self>) {
        bridge::emit_event(BackendEvent::DismissTransientUi, cx);
        if self.phase == LauncherPhase::Hidden {
            return;
        }
        self.phase = LauncherPhase::Hidden;
        if hide_window
            && let Err(error) = bridge::shell(cx).hide_palette(cx)
        {
            eprintln!("Prism could not hide the palette window: {error}");
        }
        cx.notify();
    }

    fn on_toggle(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !open {
            self.hide(false, cx);
            return;
        }
        crate::gfx::refresh_reduced_motion();
        bridge::emit_event(BackendEvent::DismissTransientUi, cx);
        self.palette_state.update(cx, |p, cx| p.reset(cx));
        self.app.update(cx, |app, cx| app.set_open_settings(false, cx));
        if self.phase == LauncherPhase::Visible {
            match bridge::shell(cx).present_palette(cx) {
                Ok(true) => self.focus_search(window, cx),
                _ => self.phase = LauncherPhase::Hidden,
            }
            cx.notify();
        } else {
            self.phase = LauncherPhase::Preparing;
            self.present(window, cx);
            cx.notify();
        }
    }

    fn present(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match bridge::shell(cx).present_palette(cx) {
            Ok(true) => {
                let weak = cx.weak_entity();
                window.on_next_frame(move |window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        if this.phase == LauncherPhase::Preparing {
                            this.phase = LauncherPhase::Visible;
                        }
                        this.focus_search(window, cx);
                        cx.notify();
                    });
                });
            }
            _ => {
                self.phase = LauncherPhase::Hidden;
            }
        }
    }

    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette.update(cx, |palette, cx| palette.focus_search(window, cx));
    }

    fn on_window_focused(&mut self, focused: bool, _window: &mut Window, cx: &mut Context<Self>) {
        if focused {
            self.blur_check = None;
            return;
        }
        self.blur_check = Some(cx.spawn(async move |this, cx| {
            Timer::after(Duration::from_millis(60)).await;
            let _ = this.update(cx, |this, cx| {
                this.blur_check = None;
                let shell = bridge::shell(cx);
                if !shell.is_window_visible(cx) {
                    bridge::emit_event(BackendEvent::DismissTransientUi, cx);
                    this.phase = LauncherPhase::Hidden;
                    cx.notify();
                    return;
                }
                if shell.owns_foreground() || shell.palette_held_open() {
                    return;
                }
                this.hide(false, cx);
            });
        }));
    }
}

fn shell(t: &Theme, content: AnyElement) -> gpui::Div {
    div()
        .relative()
        .flex()
        .flex_col()
        .size_full()
        .overflow_hidden()
        .rounded_tl(r(24.))
        .rounded_tr(r(24.))
        .rounded_bl(r(8.))
        .rounded_br(r(8.))
        .border_1()
        .border_color(hsla(t.shell_line))
        .bg(t.shell_solid.background())
        .child(
            shell_inset().bg(gpui::radial_gradient(
                gpui::point(0.5, -0.2),
                gpui::size(1.2, 0.9),
                gpui::linear_color_stop(hsla(fade(t.accent, 8.0)), 0.0),
                gpui::linear_color_stop(hsla(fade(t.accent, 0.0)), 0.55),
            )
            .color_space(gpui::ColorSpace::Oklab)),
        )
        .child(shell_inset().border_1().border_color(hsla(white(0.02))))
        .child(shell_inset().border_t(px(1.)).border_color(hsla(t.shell_hi)))
        .child(content)
}

fn shell_inset() -> gpui::Div {
    div().absolute().inset_0().rounded_tl(r(23.)).rounded_tr(r(23.)).rounded_bl(r(7.)).rounded_br(r(7.))
}

impl Render for Launcher {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.phase == LauncherPhase::Hidden {
            return div().id("launcher-hidden").size_full().into_any_element();
        }
        let (t, zoom) = theme(cx);
        let palette = self.palette.clone().into_any_element();
        let shell = shell(&t, palette);
        window.set_rem_size(px(16.0 * zoom));
        crate::gfx::set_sheet_panel(None);
        let interactive = self.phase == LauncherPhase::Visible;
        let opacity = if interactive { 1.0 } else { 0.0 };
        let body = crate::components::focus::body(cx);
        if window.focused(cx).is_none() && interactive {
            window.focus(&body);
        }

        let weak = cx.weak_entity();
        let wheel = canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                let weak = weak.clone();
                window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || !event.modifiers.control {
                        return;
                    }
                    let zoom = window.rem_size() / px(16.0);
                    let delta_y = match event.delta {
                        ScrollDelta::Lines(lines) => -lines.y * PX_PER_WHEEL_LINE / zoom,
                        ScrollDelta::Pixels(pixels) => -f32::from(pixels.y) / zoom,
                    };
                    if delta_y == 0.0 {
                        return;
                    }
                    cx.stop_propagation();
                    let _ = weak.update(cx, |this, cx| this.app.update(cx, |app, cx| app.zoom_wheel(delta_y, cx)));
                });
            },
        )
        .absolute()
        .size_full();

        let toasts = render_toast_stack(&self.app, &t, zoom, window, cx);
        let backdrop = crate::gfx::parity().map(|p| div().absolute().inset_0().bg(hsla(p.backdrop)));
        crate::components::focus::root_keys(div().id("launcher-root"), &body)
            .relative()
            .size_full()
            .children(backdrop)
            .child(self.render_stage(opacity, interactive, shell, toasts, wheel, &t))
            .child(crate::components::focus::root_listeners(zoom))
            .into_any_element()
    }
}

impl Launcher {
    fn render_stage(
        &self,
        opacity: f32,
        interactive: bool,
        shell: gpui::Div,
        toasts: impl IntoElement,
        wheel: impl IntoElement,
        t: &Theme,
    ) -> impl IntoElement {
        div()
            .id("launcher-stage")
            .relative()
            .size_full()
            .font_family(crate::theme::FONT_SANS)
            .text_size(r(14.))
            .line_height(relative(1.45))
            .text_color(hsla(t.fg))
            .opacity(opacity)
            .child(shell)
            .child(self.settings.clone())
            .child(toasts)
            .child(wheel)
            .when(!interactive, |d| d.child(div().id("stage-blocker").absolute().inset_0().occlude()))
    }
}
