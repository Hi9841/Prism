//! Direct backend surface into `prism-core`.
//!
//! Blocking work runs on `prism-core`'s runtime so it never blocks the
//! UI thread. Window operations go to the [`Shell`] that `prism-app` installs
//! as a GPUI global.

use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;

use futures::FutureExt;
use futures::future::BoxFuture;
use gpui::{App, Global};
use prism_core::backend::backend;
use prism_core::query::AppList;
pub use prism_core::catalog::{FileStamp, Thumbnail};
pub use prism_core::taskbar_customization::{CustomStartIcon, TaskbarSettings};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::lib::fixture;
use crate::lib::types::{
    AppEntry, FileSearchResponse, Phase1Response, PowerPlanHit, QuickAccessEntry, RowAction,
};

pub type BridgeResult<T> = Result<T, String>;

/// Runs a backend future on the prism-core runtime and returns a future the
/// GPUI executor can await. A panicked task is reported as an error.
fn run<T: Send + 'static>(future: impl Future<Output = BridgeResult<T>> + Send + 'static) -> impl Future<Output = BridgeResult<T>> {
    let handle = prism_core::runtime::spawn(future);
    async move { handle.await.map_err(|error| error.to_string())? }
}

fn run_infallible<T: Send + 'static>(future: impl Future<Output = T> + Send + 'static) -> impl Future<Output = BridgeResult<T>> {
    let handle = prism_core::runtime::spawn(future);
    async move { handle.await.map_err(|error| error.to_string()) }
}

/// Parses a parity fixture's JSON entry into the shared Rust type.
fn from_fixture<T: DeserializeOwned>(value: Value) -> BridgeResult<T> {
    serde_json::from_value(value).map_err(|error| error.to_string())
}

pub type PowerAction = &'static str;

/* ---------------- window (owned by prism-app) ---------------- */

/// Window operations owned by `prism-app`.
pub trait Shell: 'static {
    fn present_palette(&self, cx: &mut App) -> BridgeResult<bool>;
    fn hide_palette(&self, cx: &mut App) -> BridgeResult<()>;
    fn is_window_visible(&self, cx: &mut App) -> bool;
    fn set_always_on_top(&self, on: bool, cx: &mut App) -> BridgeResult<()>;
    fn set_window_width(&self, width: u32, cx: &mut App) -> BridgeResult<()>;
    fn set_taskbar_alignment(&self, alignment: &str, cx: &mut App) -> BridgeResult<()>;
    /// Runs the OLE drag from a foreground task and resolves when it ends.
    fn start_file_drag(&self, paths: Vec<String>, cx: &mut App) -> gpui::Task<BridgeResult<bool>>;
    fn quit(&self, cx: &mut App) -> gpui::Task<BridgeResult<()>>;
    fn app_version(&self) -> String;
    /// The window gained or lost activation.
    fn window_activation_changed(&self, active: bool, cx: &mut App);
    /// The foreground window belongs to Prism (a file dialog it opened): a
    /// focus loss to it is not a click-away.
    fn owns_foreground(&self) -> bool {
        false
    }
    /// The native side still holds the palette open (for example inside the
    /// activation grace period).
    fn palette_held_open(&self) -> bool {
        false
    }
}

#[derive(Clone)]
pub struct ShellHandle(pub Rc<dyn Shell>);

impl Global for ShellHandle {}

pub fn shell(cx: &App) -> Rc<dyn Shell> {
    cx.global::<ShellHandle>().0.clone()
}

pub fn get_app_version(cx: &App) -> String {
    shell(cx).app_version()
}

/* ---------------- events ---------------- */

#[derive(Clone, Debug)]
pub enum BackendEvent {
    /// Desired palette visibility from the shell or hotkey.
    Toggle { open: bool },
    /// The window gained or lost focus.
    WindowFocused(bool),
    /// The file index changed. `content`: entries that a search can return
    /// changed; otherwise only the index status may have changed.
    FileIndexUpdated { content: bool },
    AppsUpdated,
    SystemThemeChanged(String),
    WinModeFailed(String),
    /// UI request to hide the palette.
    CloseRequested,
    /// Dismisses open popovers, menus, or dialogs.
    DismissTransientUi,
}

pub struct EventHub;

impl gpui::EventEmitter<BackendEvent> for EventHub {}

#[derive(Clone)]
pub struct EventHubHandle(pub gpui::Entity<EventHub>);

impl Global for EventHubHandle {}

pub fn event_hub(cx: &App) -> gpui::Entity<EventHub> {
    cx.global::<EventHubHandle>().0.clone()
}

pub fn install_event_hub(cx: &mut App) -> gpui::Entity<EventHub> {
    use gpui::AppContext;
    let hub = cx.new(|_| EventHub);
    cx.set_global(EventHubHandle(hub.clone()));
    hub
}

/// Delivers one event to every subscriber.
pub fn emit_event(event: BackendEvent, cx: &mut App) {
    let hub = event_hub(cx);
    hub.update(cx, |_, cx| cx.emit(event));
}

/* ---------------- clipboard ---------------- */

pub fn copy_text(text: &str, cx: &mut App) {
    fixture::record("plugin:clipboard-manager|write_text", json!({ "text": text }));
    if fixture::get().is_some() {
        return; // parity runs never touch the real clipboard
    }
    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_owned()));
}

/* ---------------- row actions ---------------- */

/// Executes a typed [`RowAction`] synchronously on a GPUI background thread.
pub fn execute_row_action(action: RowAction) -> BridgeResult<()> {
    if let Some(fixture) = fixture::get() {
        return execute_fixture_row_action(action, fixture);
    }
    let core = backend();
    prism_core::runtime::block_on(async move {
        match action {
            RowAction::None => Ok(()),
            RowAction::LaunchApp { id } => core.launch_app(id.into()).await,
            RowAction::LaunchAppAsAdmin { id } => core.launch_app_as_admin(id.into()).await,
            RowAction::OpenPath { path } => core.open_path(path.into()).await,
            RowAction::OpenPathLocation { path } => core.open_path_location(path.into()).await,
            RowAction::RunPathAsAdmin { path } => core.run_path_as_admin(path.into()).await,
            RowAction::ShowPathProperties { path } => core.show_path_properties(path.into()).await,
            RowAction::TogglePin { path } => {
                let path = String::from(path);
                let pinned = core.is_pinned_to_taskbar(path.clone()).await;
                core.set_taskbar_pinned(path, !pinned).await
            }
            RowAction::ExecuteAction { id } => core.execute_action(id.into()).await,
            RowAction::SetPowerPlan { guid } => core.set_power_plan(guid.into()).await,
            RowAction::FocusWindow { hwnd } => core.focus_window(hwnd),
            RowAction::Clipboard(_) => Err("the clipboard is written on the UI thread".into()),
        }
    })
}

fn execute_fixture_row_action(action: RowAction, fixture: &'static fixture::Fixture) -> BridgeResult<()> {
    let delay = || {
        if fixture.launch_delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(fixture.launch_delay_ms));
        }
    };
    match action {
        RowAction::None => {}
        RowAction::LaunchApp { id } => {
            fixture::record("launch_app", json!({ "id": id }));
            delay();
        }
        RowAction::LaunchAppAsAdmin { id } => {
            fixture::record("launch_app_as_admin", json!({ "id": id }));
            delay();
        }
        RowAction::OpenPath { path } => {
            fixture::record("open_path", json!({ "path": path }));
            delay();
        }
        RowAction::OpenPathLocation { path } => {
            fixture::record("open_path_location", json!({ "path": path }));
        }
        RowAction::RunPathAsAdmin { path } => {
            fixture::record("run_path_as_admin", json!({ "path": path }));
            delay();
        }
        RowAction::ShowPathProperties { path } => {
            fixture::record("show_path_properties", json!({ "path": path }));
        }
        RowAction::TogglePin { path } => {
            fixture::record("is_pinned_to_taskbar", json!({ "path": path }));
            let pinned = fixture.pinned_to_taskbar.iter().any(|pinned| path == *pinned);
            fixture::record("set_taskbar_pinned", json!({ "path": path, "pinned": !pinned }));
        }
        RowAction::ExecuteAction { id } => {
            fixture::record("execute_action", json!({ "id": id }));
        }
        RowAction::SetPowerPlan { guid } => {
            fixture::record("set_power_plan", json!({ "guid": guid }));
        }
        RowAction::FocusWindow { hwnd } => {
            fixture::record("focus_window", json!({ "hwnd": hwnd }));
        }
        RowAction::Clipboard(_) => return Err("the clipboard is written on the UI thread".into()),
    }
    Ok(())
}

/* ---------------- rust commands ---------------- */

pub type Reply<T> = BoxFuture<'static, BridgeResult<T>>;

/// The fixture's answer, or the backend's.
fn answer<T: Send + 'static>(
    canned: impl FnOnce(&'static fixture::Fixture) -> BridgeResult<T>,
    live: impl Future<Output = BridgeResult<T>> + Send + 'static,
) -> Reply<T> {
    match fixture::get() {
        Some(f) => futures::future::ready(canned(f)).boxed(),
        None => run(live).boxed(),
    }
}

fn answer_infallible<T: Send + 'static>(
    canned: impl FnOnce(&'static fixture::Fixture) -> T,
    live: impl Future<Output = T> + Send + 'static,
) -> Reply<T> {
    match fixture::get() {
        Some(f) => futures::future::ready(Ok(canned(f))).boxed(),
        None => run_infallible(live).boxed(),
    }
}

/// A command with no fixture answer beyond success.
fn command(cmd: &str, args: Value, live: impl Future<Output = BridgeResult<()>> + Send + 'static) -> Reply<()> {
    fixture::record(cmd, args);
    answer(|_| Ok(()), live)
}

/// The app list with its icons: the backend's own, not a copy.
pub fn get_apps() -> Reply<Arc<AppList>> {
    answer(fixture_apps, async { backend().get_apps().await })
}

fn fixture_apps(fixture: &fixture::Fixture) -> BridgeResult<Arc<AppList>> {
    let apps: Vec<AppEntry> = from_fixture(Value::Array(fixture.apps.clone()))?;
    Ok(Arc::new(AppList::new(apps)))
}

pub fn refresh_apps() -> Reply<Arc<AppList>> {
    answer(
        |f| {
            fixture::record("refresh_apps", json!({}));
            fixture_apps(f)
        },
        async { backend().refresh_apps().await },
    )
}

pub fn query_phase1(query: String) -> Reply<Phase1Response> {
    let canned = query.clone();
    answer(move |f| from_fixture(f.phase1(&canned)), async move { Ok(backend().query_phase1(query)) })
}

pub fn query_power_plans(query: String) -> Reply<Vec<PowerPlanHit>> {
    let canned = query.clone();
    answer(move |f| from_fixture(f.power_plans(&canned)), async move {
        backend().query_power_plans(query).await
    })
}

pub fn execute_action(id: String) -> Reply<()> {
    command("execute_action", json!({ "id": id }), async move { backend().execute_action(id).await })
}

pub fn accept_intent(query: String, action_id: String) -> Reply<()> {
    command("accept_intent", json!({ "query": query, "actionId": action_id }), async move { backend().accept_intent(query, action_id) })
}

/// Removes the launch counts of all apps.
pub fn clear_launch_counts() -> Reply<()> {
    answer(|_| Ok(()), async { backend().clear_launch_counts() })
}

/// Removes the launch count of one app.
pub fn forget_app_launches(app_id: String) -> Reply<()> {
    answer(|_| Ok(()), async move { backend().forget_app_launches(app_id) })
}

pub fn focus_window(hwnd: i64) -> Reply<()> {
    command("focus_window", json!({ "hwnd": hwnd }), async move { backend().focus_window(hwnd) })
}

pub fn search_files(query: String, limit: usize) -> Reply<FileSearchResponse> {
    if let Some(fixture) = fixture::get().filter(|fixture| fixture.file_delay_ms > 0) {
        return run(async move {
            prism_core::runtime::sleep(std::time::Duration::from_millis(fixture.file_delay_ms)).await;
            from_fixture(fixture.search_files(&query))
        })
        .boxed();
    }
    let canned = query.clone();
    answer(move |f| from_fixture(f.search_files(&canned)), async move {
        backend().search_files(query, Some(limit)).await
    })
}

/// The file rows whose file is gone.
pub fn gone_files(paths: Vec<String>) -> Reply<Vec<String>> {
    let canned = paths.clone();
    answer_infallible(
        move |f| canned.into_iter().filter(|path| f.gone_files.contains(path)).collect(),
        async move { backend().gone_paths(paths).await },
    )
}

pub fn file_index_status() -> Reply<FileSearchResponse> {
    answer(|f| from_fixture(f.search_files("")), async { backend().file_index_status().await })
}

pub fn rebuild_file_index() -> Reply<()> {
    command("rebuild_file_index", json!({}), async {
        backend().rebuild_file_index();
        Ok(())
    })
}

/// Previews for many paths in one round trip, returned in input order.
pub fn get_file_thumbnails(requests: Vec<(String, Option<FileStamp>)>) -> Reply<Vec<Thumbnail>> {
    let count = requests.len();
    let canned: Vec<String> = requests.iter().map(|(path, _)| path.clone()).collect();
    answer_infallible(
        move |f| f.thumbnails(&canned).into_iter().map(|image| Thumbnail::Read { stamp: None, image }).collect(),
        async move {
            let mut thumbnails = backend().get_file_thumbnails(requests).await;
            thumbnails.resize(count, Thumbnail::Read { stamp: None, image: None });
            thumbnails
        },
    )
}

pub fn get_quick_access() -> Reply<Vec<QuickAccessEntry>> {
    answer(|f| from_fixture(f.quick_access.clone()), async { Ok(backend().get_quick_access().await) })
}

pub fn perform_power_action(action: &'static str) -> Reply<()> {
    command("perform_power_action", json!({ "action": action }), async move { backend().perform_power_action(action.to_owned()).await })
}

pub fn existing_paths(paths: Vec<String>) -> Reply<Vec<String>> {
    let canned = paths.clone();
    answer_infallible(move |f| f.existing(&canned), async move { backend().existing_paths(paths).await })
}

pub fn is_pinned_to_taskbar(path: String) -> Reply<bool> {
    fixture::record("is_pinned_to_taskbar", json!({ "path": path }));
    let canned = path.clone();
    answer_infallible(move |f| f.pinned_to_taskbar.contains(&canned), async move {
        backend().is_pinned_to_taskbar(path).await
    })
}

pub fn set_power_plan(guid: String) -> Reply<()> {
    command("set_power_plan", json!({ "guid": guid }), async move { backend().set_power_plan(guid).await })
}

pub fn get_taskbar_settings() -> Reply<TaskbarSettings> {
    answer(|f| from_fixture(f.taskbar.clone()), async { backend().get_taskbar_settings().await })
}

pub fn set_taskbar_thickness(value: String) -> Reply<()> {
    command("set_taskbar_thickness", json!({ "value": value }), async move { backend().set_taskbar_thickness(value) })
}

pub fn set_taskbar_auto_hide(enabled: bool) -> Reply<()> {
    command("set_taskbar_auto_hide", json!({ "enabled": enabled }), async move { backend().set_taskbar_auto_hide(enabled) })
}

pub fn set_taskbar_combine_buttons(value: String) -> Reply<()> {
    command("set_taskbar_combine_buttons", json!({ "value": value }), async move { backend().set_taskbar_combine_buttons(value) })
}

pub fn set_taskbar_start_icon(value: String) -> Reply<()> {
    command("set_taskbar_start_icon", json!({ "value": value }), async move { backend().set_taskbar_start_icon(value).await })
}

pub fn set_custom_start_icon(png: Vec<u8>) -> Reply<()> {
    use base64::Engine;
    let base64_png = base64::engine::general_purpose::STANDARD.encode(png);
    command("set_custom_start_icon", json!({}), async move { backend().set_custom_start_icon(base64_png).await })
}

pub fn select_custom_start_icon(id: String) -> Reply<()> {
    command("select_custom_start_icon", json!({ "id": id }), async move { backend().select_custom_start_icon(id).await })
}

pub fn remove_custom_start_icon(id: String) -> Reply<()> {
    command("remove_custom_start_icon", json!({ "id": id }), async move { backend().remove_custom_start_icon(id).await })
}

pub fn get_system_theme() -> String {
    match fixture::get() {
        Some(f) if !f.system_theme.is_empty() => f.system_theme.clone(),
        Some(_) => "dark".into(),
        None => backend().get_system_theme(),
    }
}

pub fn set_shortcut(combo: String) -> Reply<()> {
    command("set_shortcut", json!({ "combo": combo }), async move { backend().set_shortcut(combo).await })
}

pub fn set_taskbar_scroll_volume(enabled: bool) {
    fixture::record("set_taskbar_scroll_volume", json!({ "enabled": enabled }));
    if fixture::get().is_none() {
        backend().set_taskbar_scroll_volume(enabled);
    }
}

pub fn set_osd_accent(accent: &str) {
    fixture::record("set_osd_accent", json!({ "accent": accent }));
    if fixture::get().is_none() {
        backend().set_osd_accent(accent.to_owned());
    }
}

pub fn load_state() -> Reply<Value> {
    answer(|f| Ok(f.state.clone()), async { backend().load_state() })
}

pub fn save_state(state: Value) -> Reply<()> {
    command("save_state", json!({ "state": state.clone() }), async move { backend().save_state(state) })
}
