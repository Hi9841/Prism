//! The footer update button (`src/features/updater/UpdateControl.tsx`).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{Context, Entity, ParentElement, Render, Styled, Task, Timer, Window, div, prelude::*, relative};

use crate::components::ui::{IconButtonProps, icon_button, title_tooltip, truncate, weight};
use crate::features::updater::client::{self as updater, DownloadEvent, Update};
use crate::gfx::{Tween, icon, motion_ms, r};
use crate::lib::bridge::{self, BackendEvent};
use crate::state::app::{AppState, ToastKind, app_state, theme};
use crate::theme::{hsla, motion};
use crate::transition::{self, Timing};

const CHECK_INTERVAL_MS: u64 = 60 * 60 * 1000;
const MIN_BACKGROUND_CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);
const MIN_FORCED_CHECK_INTERVAL: Duration = Duration::from_secs(60);
const NETWORK_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

fn should_check_for_update(last_check_at: Option<Instant>, now: Instant, force: bool, manual: bool) -> bool {
    if manual {
        return true;
    }
    let Some(last) = last_check_at else { return true };
    let interval = if force { MIN_FORCED_CHECK_INTERVAL } else { MIN_BACKGROUND_CHECK_INTERVAL };
    now.saturating_duration_since(last) >= interval
}

fn update_percent(downloaded: u64, total: Option<u64>) -> Option<u8> {
    let total = total.filter(|&t| t > 0)?;
    let pct = ((downloaded as f64 / total as f64) * 100.0).round().clamp(0.0, 100.0) as u8;
    Some(pct)
}

#[derive(Clone, Debug, PartialEq)]
enum ViewState {
    Hidden,
    Available { version: String },
    Saving { version: String },
    Downloading { version: String, downloaded: u64, total: Option<u64> },
    Installing { version: String },
    Failed { version: String },
}

pub struct UpdateControl {
    app: Entity<AppState>,
    view: ViewState,
    update: Option<Update>,
    check_in_flight: Option<Task<()>>,
    install_in_flight: bool,
    install_generation: u64,
    last_check_at: Option<Instant>,
    force_check_pending: bool,
    /// The user asked for the running check: its result shows as a toast.
    manual_check: bool,
    current_version: String,
    _interval: Task<()>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl UpdateControl {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let hub = bridge::event_hub(cx);
        let sub = cx.subscribe(&hub, |this, _, event: &BackendEvent, cx| {
            if matches!(event, BackendEvent::Toggle { open: true }) {
                this.check_for_update(true, false, cx);
            }
        });
        let interval = cx.spawn(async move |this, cx| {
            // enforce-ignore timer-loop: one look an hour for an update, also while hidden
            loop {
                Timer::after(Duration::from_millis(CHECK_INTERVAL_MS)).await;
                if this.update(cx, |this, cx| this.check_for_update(false, false, cx)).is_err() {
                    return;
                }
            }
        });
        let mut this = Self {
            app: app_state(cx),
            view: ViewState::Hidden,
            update: None,
            check_in_flight: None,
            install_in_flight: false,
            install_generation: 0,
            last_check_at: None,
            force_check_pending: false,
            manual_check: false,
            current_version: bridge::get_app_version(cx),
            _interval: interval,
            _subscriptions: vec![sub],
        };
        this.check_for_update(false, false, cx);
        this
    }

    fn check_for_update(&mut self, force: bool, manual: bool, cx: &mut Context<Self>) {
        if self.install_in_flight {
            return;
        }
        if self.check_in_flight.is_some() {
            if manual {
                self.manual_check = true;
                cx.notify();
            } else if force {
                self.force_check_pending = true;
            }
            return;
        }
        let now = Instant::now();
        if !should_check_for_update(self.last_check_at, now, force, manual) {
            return;
        }
        self.last_check_at = Some(now);
        self.manual_check = manual;
        if manual {
            cx.notify();
        }
        let generation = self.install_generation;
        let version = self.current_version.clone();
        self.check_in_flight = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { updater::check(NETWORK_TIMEOUT, force || manual, &version) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let manual = std::mem::take(&mut this.manual_check);
                if generation == this.install_generation {
                    match result {
                        Ok(None) => {
                            this.update = None;
                            this.view = ViewState::Hidden;
                            if manual {
                                let version = format!("Version {}", this.current_version);
                                this.app.update(cx, |app, cx| {
                                    app.show_toast("Prism is up to date", Some(version), ToastKind::Success, cx)
                                });
                            }
                        }
                        Ok(Some(update)) => {
                            this.view = ViewState::Available { version: update.version.clone() };
                            this.update = Some(update);
                        }
                        Err(error) => {
                            prism_core::logs::debug_trace(&format!("update-check-failed {error}"));
                            if manual {
                                this.update = None;
                                this.view = ViewState::Failed { version: "latest".into() };
                                this.app.update(cx, |app, cx| {
                                    app.show_toast("Update check failed", Some(error), ToastKind::Error, cx)
                                });
                            }
                        }
                    }
                }
                this.check_in_flight = None;
                if this.force_check_pending && !this.install_in_flight {
                    this.force_check_pending = false;
                    this.check_for_update(true, false, cx);
                }
                cx.notify();
            });
        }));
    }

    fn install_update(&mut self, cx: &mut Context<Self>) {
        if self.install_in_flight {
            return;
        }
        let Some(update) = self.update.clone() else {
            if matches!(self.view, ViewState::Failed { .. }) {
                self.check_for_update(true, true, cx);
            }
            return;
        };
        if matches!(self.view, ViewState::Downloading { .. } | ViewState::Installing { .. }) {
            return;
        }
        self.install_in_flight = true;
        self.install_generation += 1;
        let version = update.version.clone();
        self.view = ViewState::Saving { version: version.clone() };
        cx.notify();
        let app = self.app.clone();
        cx.spawn(async move |this, cx| {
            let mut saving = true;
            let result: Result<(), String> = async {
                let flush = app.update(cx, |app, cx| app.flush_persistence(cx)).map_err(|e| e.to_string())?;
                flush.await?;
                saving = false;
                let progress = Arc::new(Mutex::new((0u64, None::<u64>)));
                let _ = this.update(cx, |this, cx| {
                    this.view = ViewState::Downloading { version: version.clone(), downloaded: 0, total: None };
                    cx.notify();
                });
                let sink = progress.clone();
                let download_update = update.clone();
                let download = cx.background_spawn(async move {
                    updater::download(&download_update, DOWNLOAD_TIMEOUT, |event| {
                        let mut state = sink.lock().unwrap_or_else(|e| e.into_inner());
                        match event {
                            DownloadEvent::Started { content_length } => state.1 = content_length,
                            DownloadEvent::Progress { chunk_length } => state.0 += chunk_length,
                        }
                    })
                });
                // Mirror the progress into the view while the download runs.
                let poll_version = version.clone();
                let poll_progress = progress.clone();
                let poll = this.update(cx, |_, cx| {
                    // enforce-ignore timer-loop: the end of the download drops this task
                    cx.spawn(async move |this, cx| loop {
                        Timer::after(Duration::from_millis(100)).await;
                        let (downloaded, total) = *poll_progress.lock().unwrap_or_else(|e| e.into_inner());
                        let alive = this.update(cx, |this, cx| {
                            if matches!(this.view, ViewState::Downloading { .. }) {
                                this.view =
                                    ViewState::Downloading { version: poll_version.clone(), downloaded, total };
                                cx.notify();
                            }
                        });
                        if alive.is_err() {
                            return;
                        }
                    })
                });
                let bytes = download.await;
                drop(poll);
                let bytes = bytes?;
                // Settings can change during a long download. Flush again
                // immediately before handing control to the installer.
                saving = true;
                let _ = this.update(cx, |this, cx| {
                    this.view = ViewState::Saving { version: version.clone() };
                    cx.notify();
                });
                let flush = app.update(cx, |app, cx| app.flush_persistence(cx)).map_err(|e| e.to_string())?;
                flush.await?;
                saving = false;
                let _ = this.update(cx, |this, cx| {
                    this.view = ViewState::Installing { version: version.clone() };
                    cx.notify();
                });
                let install_update = update.clone();
                cx.background_spawn(async move { updater::install(&install_update, &bytes) }).await?;
                let quit = cx.update(|cx| bridge::shell(cx).quit(cx)).map_err(|e| e.to_string())?;
                quit.await
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.install_in_flight = false;
                if let Err(error) = result {
                    this.view = ViewState::Failed { version: version.clone() };
                    let title = if saving { "Settings not saved" } else { "Update failed" };
                    app.update(cx, |app, cx| app.show_toast(title, Some(error.to_string()), ToastKind::Error, cx));
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl UpdateControl {
    /// The control shows a labeled button, not only its icon.
    pub fn is_labeled(&self) -> bool {
        self.view != ViewState::Hidden
    }
}

/// One icon in the cross-fading stack (`.icon-swap`, 300 ms).
fn swap_icon(
    id: &str,
    name: &str,
    visible: bool,
    color: crate::theme::Rgba,
    spin: bool,
    window: &mut Window,
    cx: &mut gpui::App,
) -> gpui::AnyElement {
    let state = window.use_keyed_state(gpui::ElementId::Name(id.to_owned().into()), cx, |_, _| {
        Tween::at(if visible { 1.0 } else { 0.0 })
    });
    let target = if visible { 1.0 } else { 0.0 };
    if state.read(cx).target() != target {
        state.update(cx, |s, _| s.set(target, motion_ms(motion::BASE_MS), motion::icon_swap));
    }
    let p = state.read(cx).animate(window);
    let scale = 0.93 + 0.07 * p;
    let transform = if spin {
        // `animate-spin`: one turn per `SPIN_MS`, linear.
        window.request_animation_frame();
        let turn = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis()
            % motion::SPIN_MS as u128) as f32
            / motion::SPIN_MS as f32;
        gpui::Transformation::rotate(gpui::radians(turn * std::f32::consts::TAU)).with_scaling(gpui::size(scale, scale))
    } else {
        gpui::Transformation::scale(gpui::size(scale, scale))
    };
    let glyph = icon(name, 14., color).with_transformation(transform);
    div().absolute().inset_0().flex().items_center().justify_center().opacity(p).child(glyph).into_any_element()
}

impl Render for UpdateControl {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (t, _zoom) = theme(cx);
        if self.view == ViewState::Hidden {
            if self.manual_check {
                return div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(r(32.))
                    .child(crate::gfx::spinning_icon("loader-circle", 14., t.fg_tertiary))
                    .into_any_element();
            }
            let this = cx.entity().downgrade();
            return icon_button(
                "update-check",
                IconButtonProps {
                    label: "Check for updates",
                    icon_name: "arrow-down-to-line",
                    icon_size: 14.,
                    active: false,
                    disabled: false,
                    focus: None,
                },
                &t,
                move |_, cx| {
                    let _ = this.update(cx, |this, cx| this.check_for_update(true, true, cx));
                },
                window,
                cx,
            )
            .into_any_element();
        }
        let version = match &self.view {
            ViewState::Available { version }
            | ViewState::Saving { version }
            | ViewState::Downloading { version, .. }
            | ViewState::Installing { version }
            | ViewState::Failed { version } => version.trim_start_matches(['v', 'V']).to_owned(),
            ViewState::Hidden => String::new(),
        };
        let busy = matches!(self.view, ViewState::Saving { .. } | ViewState::Downloading { .. } | ViewState::Installing { .. });
        let failed = matches!(self.view, ViewState::Failed { .. });
        let percent = match &self.view {
            ViewState::Downloading { downloaded, total, .. } => update_percent(*downloaded, *total),
            _ => None,
        };
        let label = match &self.view {
            ViewState::Available { .. } => format!("Update v{version}"),
            ViewState::Saving { .. } => "Saving settings".into(),
            ViewState::Downloading { .. } => match percent {
                Some(p) => format!("Update {p}%"),
                None => "Downloading".into(),
            },
            ViewState::Installing { .. } => "Installing".into(),
            _ => "Retry update".into(),
        };
        let title = if failed {
            format!("Retry Prism v{version} update")
        } else if busy {
            format!("{label} Prism v{version}")
        } else {
            format!("Install Prism v{version}")
        };
        let (bg, fg, hover_bg, hover_fg) = if failed {
            (t.danger_soft, t.danger, t.danger_soft, t.danger)
        } else if busy {
            (t.surface, t.fg_secondary, t.surface, t.fg_secondary)
        } else {
            (t.accent_soft, t.accent_text, t.surface_active, t.fg)
        };
        // `.press`: color, background-color, opacity, and scale; the icons follow the text color.
        let key = gpui::ElementId::Name("update-install".into());
        let paint = transition::hover_paint(&key, (fg, hover_fg), (bg, hover_bg), Timing::PRESS, window, cx);
        let opacity = transition::number(&key, "opacity", if failed && paint.hovered { 0.9 } else { 1.0 }, Timing::PRESS, window, cx);
        let icon_color = paint.text;
        let button = transition::press(div().id(key.clone()), &key, !busy, window, cx);
        crate::components::focus::button(button, !busy, &t)
            .tooltip(title_tooltip(title, t.mode))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .gap(r(6.))
            .h(r(32.))
            .w(r(112.))
            .min_w_0()
            .px(r(10.))
            .rounded(r(7.))
            .text_size(r(11.))
            .font_weight(weight(600.))
            .line_height(relative(1.45))
            .bg(hsla(paint.bg))
            .text_color(hsla(paint.text))
            .opacity(opacity)
            .when(!busy, |d| d.on_click(cx.listener(|this, _, _, cx| this.install_update(cx))))
            .child(
                div()
                    .relative()
                    .flex_none()
                    .size(r(14.))
                    .child(swap_icon("update-busy", "loader-circle", busy, icon_color, busy, window, cx))
                    .child(swap_icon("update-failed", "circle-alert", failed, icon_color, false, window, cx))
                    .child(swap_icon("update-ready", "arrow-down-to-line", !busy && !failed, icon_color, false, window, cx)),
            )
            .child(crate::theme::tabular_nums(truncate(label)))
            .child(paint.tracker)
            .into_any_element()
    }
}
