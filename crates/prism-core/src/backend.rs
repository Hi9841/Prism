//! The commands of the palette backend (RULEBOOK A4). Each public method is
//! one former `#[tauri::command]` body, and the UI calls it directly. Effects
//! that need the window or the event loop go through [`crate::host`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use crate::win32::WriteError;
use crate::settings::{
    migrate_state_value, startup_shortcut, startup_taskbar_alignment, validate_shortcut,
    validate_state,
};
use prism_vocab::settings::{STATE_VERSION, WIN_SHORTCUT};
use crate::{
    apps, audio_hook, audio_osd, catalog, perf, power, query, reader, start_menu, taskbar,
    taskbar_alignment, taskbar_customization, theme, win_key,
};

const STARTUP_SHELL_RETRY_DELAY: Duration = Duration::from_millis(250);
/// Two minutes of attempts while Explorer runs; a launch at sign-in can come
/// long before Explorer's taskbar, and that wait does not count.
const STARTUP_SHELL_RETRY_ATTEMPTS: usize = 480;
const STARTUP_ALIGNMENT_DELAY: Duration = Duration::from_secs(1);
/// How long an opening trusts the last look at the files of every app.
const APP_FILES_CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// After a scan that failed, the openings do not ask for another one this long.
const APP_SCAN_RETRY_DELAY: Duration = Duration::from_secs(60 * 60);

pub struct Backend {
    /// The last scan, shared with the UI.
    apps_cache: Mutex<Option<Arc<query::AppList>>>,
    /// When the in-memory index was scanned. Compared with shortcut and
    /// install-folder mtimes so a long-running session can pick up new apps.
    apps_indexed_at: Mutex<Option<SystemTime>>,
    apps_scan_lock: crate::runtime::AsyncMutex,
    /// When an opening last looked at the files of every app.
    app_files_checked_at: Mutex<Option<Instant>>,
    app_scan_failed_at: Mutex<Option<Instant>>,
    file_index: catalog::FileIndex,
    intent: query::IntentStore,
    launches: query::LaunchStore,
    shortcut: Mutex<String>,
    shortcut_generation: AtomicU64,
    shutting_down: AtomicBool,
}

static BACKEND: OnceLock<Backend> = OnceLock::new();

/// The process-wide backend.
pub fn backend() -> &'static Backend {
    BACKEND.get_or_init(|| Backend {
        apps_cache: Mutex::new(None),
        apps_indexed_at: Mutex::new(None),
        apps_scan_lock: Default::default(),
        app_files_checked_at: Mutex::new(None),
        app_scan_failed_at: Mutex::new(None),
        file_index: catalog::FileIndex::default(),
        intent: query::IntentStore::new(),
        launches: query::LaunchStore::new(),
        shortcut: Mutex::new(String::new()),
        shortcut_generation: AtomicU64::new(0),
        shutting_down: AtomicBool::new(false),
    })
}

/// Handles the internal crash-recovery mode before the app starts. Returns
/// true when this process was launched as the watchdog.
pub fn run_start_restore_watchdog_if_requested() -> bool {
    start_menu::run_watchdog_from_args()
}

pub fn launched_for_autostart() -> bool {
    std::env::args_os()
        .skip(1)
        .any(|argument| argument == std::ffi::OsStr::new("--autostart"))
}

/// Task Manager's Startup apps switch for Prism's Run entry. Windows keeps it
/// in `StartupApproved\Run`: an odd first byte means disabled. The sign-in
/// task starts Prism outside the Run queue, so Prism honors the switch itself.
pub fn autostart_disabled_by_user() -> bool {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_BINARY};
    let mut data = [0u8; 64];
    let mut size = data.len() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"),
            w!("Prism"),
            RRF_RT_REG_BINARY,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    status.is_ok() && size > 0 && data[0] & 1 == 1
}

fn apps_cache_path() -> PathBuf {
    apps_file(&crate::host::data_dir())
}

/// The app list in the data folder.
pub(crate) fn apps_file(folder: &Path) -> PathBuf {
    folder.join("apps.json")
}

fn join_error(context: &str, error: crate::runtime::JoinError) -> String {
    format!("{context}: {error}")
}

impl Backend {
    /// The backend part of app setup. Requires an installed host.
    pub fn start(&'static self, persisted: Option<&serde_json::Value>) {
        if let Err(error) = start_menu::recover_stale() {
            crate::logs::error("restore the Start provider setting of a crashed run", &error);
        }
        // Repair the taskbar band if a previous instance crashed while
        // the palette was open.
        crate::runtime::spawn_blocking(taskbar::recover);
        let alignment = startup_taskbar_alignment(persisted);
        if let Err(error) = taskbar_alignment::initialize(&alignment) {
            crate::logs::error("apply the taskbar alignment at start", &error);
        }
        schedule_startup_taskbar_alignment();
        crate::runtime::spawn_blocking(taskbar_customization::init);
        let scroll_volume = persisted.and_then(|state| state.pointer("/settings/taskbarScrollVolume")?.as_bool());
        audio_hook::init(scroll_volume.unwrap_or(true));
        theme::watch();
        // Install the persisted shortcut first: Prism must own the Win key as
        // soon as it runs, and nothing below is needed for it. A fresh,
        // corrupt, or incomplete state defaults natively to Win, so first-run
        // activation never waits on the UI. The Explorer bridge is
        // initialized off the UI thread.
        self.apply_startup_shortcut(startup_shortcut(persisted));
        let app_data_dir = crate::host::data_dir();
        self.intent.set_path(app_data_dir.join("intent-cache.json"));
        self.launches.set_path(app_data_dir.join("launch-counts.json"));
        for store in query::ACTION_SOURCES.iter().filter_map(|source| source.store) {
            let folder = app_data_dir.clone();
            crate::runtime::spawn_blocking(move || store.warm(&folder));
        }
        catalog::warm(self.file_index.clone(), app_data_dir);
        self.warm_apps();
    }

    /// Shows the saved list, then checks it.
    fn warm_apps(&'static self) {
        crate::runtime::spawn(async move {
            if self.get_apps().await.is_ok() {
                // This check covers the files of the apps too.
                if let Ok(mut checked_at) = self.app_files_checked_at.lock() {
                    *checked_at = Some(Instant::now());
                }
                self.rescan_apps_if(|apps, scanned_at| apps::needs_scan(apps, scanned_at, &apps_cache_path())).await;
            }
        });
    }

    fn publish_app_index(&self, index: apps::AppIndex) -> Arc<query::AppList> {
        if let Ok(mut indexed_at) = self.apps_indexed_at.lock() {
            *indexed_at = Some(index.scanned_at);
        }
        let apps = Arc::new(query::AppList::new(index.apps));
        if let Ok(mut cache) = self.apps_cache.lock() {
            *cache = Some(apps.clone());
        }
        apps
    }

    /// The last scan, or `None` while the first one runs.
    fn app_list(&self) -> Option<Arc<query::AppList>> {
        self.apps_cache.lock().ok()?.clone()
    }

    /// On palette open, rescan when a shortcut, an install folder, or a
    /// registration changed, or an indexed app was updated in place, after the
    /// in-memory index was built. The check is off the Win-key path; the UI
    /// hears `apps-updated` once the new list is published.
    pub fn schedule_installed_apps_refresh(&'static self) {
        crate::runtime::spawn(async move {
            // An update in place changes an icon at most. That check reads the
            // stamps of some 400 files, so not every opening asks for it.
            let now = Instant::now();
            let files_too = self.app_files_checked_at.lock().is_ok_and(|mut checked_at| {
                let due = checked_at.is_none_or(|at| now.duration_since(at) >= APP_FILES_CHECK_INTERVAL);
                if due {
                    *checked_at = Some(now);
                }
                due
            });
            self.rescan_apps_if(move |apps, scanned_at| {
                apps::installs_changed_since(scanned_at)
                    || apps::is_old(scanned_at)
                    || files_too && apps::apps_updated_since(&apps::watched_files(apps), scanned_at)
            })
            .await;
        });
    }

    /// Scans when `changed` says so of the list and the time of its scan, and
    /// tells the UI when the scan found other apps.
    async fn rescan_apps_if(&self, changed: impl Fn(&query::AppList, SystemTime) -> bool + Copy + Send + 'static) {
        let is_changed = || async move {
            let failed_at = self.app_scan_failed_at.lock().ok().and_then(|guard| *guard);
            if failed_at.is_some_and(|at| at.elapsed() < APP_SCAN_RETRY_DELAY) {
                return false;
            }
            let since = self.apps_indexed_at.lock().ok().and_then(|guard| *guard);
            let (Some(apps), Some(since)) = (self.app_list(), since) else { return false };
            crate::runtime::spawn_blocking(move || changed(&apps, since)).await.unwrap_or(false)
        };
        if !is_changed().await {
            return;
        }
        let _scan_guard = self.apps_scan_lock.lock().await;
        // The scan that this one waited for may have seen the change.
        if !is_changed().await {
            return;
        }
        let last = self.app_list();
        match self.scan_apps(reader::List::Apps).await {
            Ok(index) => {
                if last.is_some_and(|last| **last == *index.apps) {
                    // The UI keeps the list that it shares with the backend.
                    if let Ok(mut indexed_at) = self.apps_indexed_at.lock() {
                        *indexed_at = Some(index.scanned_at);
                    }
                } else {
                    self.publish_app_index(index);
                    crate::host::emit(crate::host::CoreEvent::AppsUpdated);
                }
            }
            Err(error) => {
                crate::logs::error("scan the apps", &error);
                if let Ok(mut failed_at) = self.app_scan_failed_at.lock() {
                    *failed_at = Some(Instant::now());
                }
            }
        }
    }

    /// Scans into `apps.json` and loads the list from there.
    async fn scan_apps(&self, list: reader::List) -> Result<apps::AppIndex, String> {
        crate::runtime::spawn_blocking(move || {
            let folder = crate::host::data_dir();
            // The file has the time in whole milliseconds.
            let started = SystemTime::now() - Duration::from_millis(1);
            let read = reader::read(&folder, list);
            let saved = apps::load(&apps_file(&folder));
            match (read, saved) {
                (Ok(()), Some(index)) if index.scanned_at >= started => Ok(index),
                // The last list still serves.
                (Err(error), Some(_)) => Err(error),
                // The reader could not write its file (a full disk, a folder
                // without rights), or it fails each time (an antivirus that
                // ends it) and there is no list yet: scan here.
                _ => apps::scan_force(&apps_file(&folder)),
            }
        })
        .await
        .map_err(|error| join_error("app scan task failed", error))?
    }

    pub async fn get_apps(&self) -> Result<Arc<query::AppList>, String> {
        let timer = perf::start();
        if let Some(list) = self.app_list() {
            perf::finish(timer, "get_apps_cache", || format!("count={}", list.len()));
            return Ok(list);
        }
        // Fast repeated opens can overlap the initial request. Only one scan
        // should touch the filesystem and icon cache; waiters recheck the
        // populated in-memory cache after the first scan completes.
        let _scan_guard = self.apps_scan_lock.lock().await;
        if let Some(list) = self.app_list() {
            perf::finish(timer, "get_apps_cache_after_wait", || {
                format!("count={}", list.len())
            });
            return Ok(list);
        }
        // The saved list shows at once, however old: `warm_apps` checks it.
        let saved = crate::runtime::spawn_blocking(|| apps::load(&apps_cache_path())).await.ok().flatten();
        let index = match saved {
            Some(index) => index,
            None => self.scan_apps(reader::List::AllApps).await?,
        };
        let list = self.publish_app_index(index);
        perf::finish(timer, "get_apps_scan", || format!("count={}", list.len()));
        Ok(list)
    }

    /// Reads the apps, the tools and the settings of Windows again, all of it.
    pub async fn refresh_apps(&self) -> Result<Arc<query::AppList>, String> {
        let _scan_guard = self.apps_scan_lock.lock().await;
        let stores: Vec<_> = query::ACTION_SOURCES
            .iter()
            .filter_map(|source| source.store)
            .map(|store| crate::runtime::spawn_blocking(|| store.read_again(&crate::host::data_dir())))
            .collect();
        let index = self.scan_apps(reader::List::AllApps).await;
        for store in stores {
            let _ = store.await;
        }
        Ok(self.publish_app_index(index?))
    }

    fn cached_app(&self, id: &str) -> Result<apps::AppEntry, String> {
        self.app_list()
            .and_then(|list| list.iter().find(|app| app.app_id == id).cloned())
            .ok_or_else(|| "unknown app id".to_string())
    }

    pub async fn launch_app(&self, id: String) -> Result<(), String> {
        let timer = perf::start();
        // Only launch apps that came from our own scan.
        let entry = self.cached_app(&id)?;
        let detail = timer.map(|_| format!("name={};source={}", entry.name, entry.source));
        let result = crate::runtime::spawn_blocking(move || crate::launch::launch(&entry))
            .await
            .map_err(|e| join_error("launch task failed", e))?;
        perf::finish(timer, "launch_app", || detail.unwrap_or_default());
        if result.is_ok() {
            self.count_launch(&id);
        }
        result
    }

    pub async fn launch_app_as_admin(&self, id: String) -> Result<(), String> {
        let entry = self.cached_app(&id)?;
        crate::runtime::spawn_blocking(move || crate::launch::launch_elevated(&entry))
            .await
            .map_err(|e| join_error("elevated launch task failed", e))??;
        self.count_launch(&id);
        Ok(())
    }

    /// A launch that works counts for search ranking. A failed save does not
    /// fail the launch: the app is already open.
    fn count_launch(&self, id: &str) {
        let _ = self.launches.record(id);
    }

    /// Removes the launch counts of all apps (the Recent items "Clear" action).
    pub fn clear_launch_counts(&self) -> Result<(), String> {
        self.launches.clear()
    }

    /// Removes the launch count of one app (Recent items "Remove").
    pub fn forget_app_launches(&self, id: String) -> Result<(), String> {
        self.launches.forget(&id)
    }

    pub async fn open_path(&self, path: String) -> Result<(), String> {
        let timer = perf::start();
        let path = PathBuf::from(path);
        if !path.is_absolute() || !path.exists() {
            return Err("path must be an existing absolute file or folder".to_string());
        }
        let is_dir = timer.is_some() && path.is_dir();
        let result = crate::runtime::spawn_blocking(move || crate::launch::open_path(&path))
            .await
            .map_err(|e| join_error("open path task failed", e))?;
        perf::finish(timer, "open_path", || if is_dir { "kind=directory" } else { "kind=file" }.into());
        result
    }

    pub async fn open_path_location(&self, path: String) -> Result<(), String> {
        let timer = perf::start();
        let path = PathBuf::from(path);
        if !path.is_absolute() || !path.exists() {
            return Err("path must be an existing absolute file or folder".to_string());
        }
        let result = crate::runtime::spawn_blocking(move || crate::launch::open_path_location(&path))
            .await
            .map_err(|e| join_error("open path location task failed", e))?;
        perf::finish(timer, "open_path_location", String::new);
        result
    }

    pub async fn run_path_as_admin(&self, path: String) -> Result<(), String> {
        let path = PathBuf::from(path);
        if !path.is_absolute() || !path.is_file() {
            return Err("path must be an existing absolute file".to_string());
        }
        crate::runtime::spawn_blocking(move || crate::launch::launch_path_elevated(&path, None, None))
            .await
            .map_err(|e| join_error("run as administrator task failed", e))?
    }

    pub async fn is_pinned_to_taskbar(&self, path: String) -> bool {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return false;
        }
        crate::runtime::spawn_blocking(move || crate::taskbar_pin::is_pinned_to_taskbar(&path))
            .await
            .unwrap_or(false)
    }

    pub async fn set_taskbar_pinned(&self, path: String, pinned: bool) -> Result<(), String> {
        let path = PathBuf::from(path);
        if !path.is_absolute() || !path.exists() {
            return Err("path must be an existing absolute file".to_string());
        }
        crate::runtime::spawn_blocking(move || crate::taskbar_pin::set_taskbar_pinned(&path, pinned))
            .await
            .map_err(|e| join_error("taskbar pin task failed", e))?
    }

    pub async fn show_path_properties(&self, path: String) -> Result<(), String> {
        let path = PathBuf::from(path);
        if !path.is_absolute() || !path.exists() {
            return Err("path must be an existing absolute file or folder".to_string());
        }
        crate::runtime::spawn_blocking(move || crate::launch::show_properties(&path))
            .await
            .map_err(|e| join_error("properties task failed", e))?
    }

    /// The validated paths for `start_file_drag`. The drag itself runs on the
    /// UI thread in the app.
    pub fn drag_paths(&self, paths: Vec<String>) -> Result<Vec<PathBuf>, String> {
        if paths.is_empty() {
            return Err("No file paths provided".to_string());
        }
        let path_bufs: Vec<PathBuf> = paths
            .into_iter()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute() && p.exists())
            .collect();
        if path_bufs.is_empty() {
            return Err("No existing absolute file paths provided for drag".to_string());
        }
        Ok(path_bufs)
    }

    pub fn query_phase1(&self, query: String) -> query::Phase1Response {
        let timer = perf::start();
        let windows = query::recent_open_windows();
        let apps = self.app_list().unwrap_or_default();
        let response = query::phase1(&query, &apps, &windows, &self.intent, &self.launches);
        perf::finish(timer, "query_phase1", || {
            format!(
                "queryLength={};actions={};apps={};windows={}",
                query.chars().count(),
                response.actions.len(),
                response.apps.len(),
                response.windows.len()
            )
        });
        response
    }

    pub async fn query_power_plans(
        &self,
        query: String,
    ) -> Result<Vec<power::PowerPlanHit>, String> {
        crate::runtime::spawn_blocking(move || power::search(&query))
            .await
            .map_err(|error| join_error("power plan query task failed", error))?
    }

    pub async fn execute_action(&self, id: String) -> Result<(), String> {
        crate::runtime::spawn_blocking(move || query::execute(&id))
            .await
            .map_err(|error| join_error("action task failed", error))?
    }

    pub fn accept_intent(&self, query: String, action_id: String) -> Result<(), String> {
        query::accept_intent(&query, &action_id, &self.intent)
    }

    pub fn focus_window(&self, hwnd: i64) -> Result<(), String> {
        query::focus_window(hwnd)
    }

    /// Phase 2: file search over the in-memory file index. The UI must not block Phase 1 on this.
    pub async fn search_files(
        &self,
        query: String,
        limit: Option<usize>,
    ) -> Result<catalog::types::FileSearchResponse, String> {
        let timer = perf::start();
        let query_length = timer.map(|_| query.chars().count()).unwrap_or_default();
        let index = self.file_index.clone();
        // Allocate the generation before scheduling. Worker start order is not
        // request order, so allocating inside spawn_blocking lets an older query
        // supersede a newer one.
        let generation = index.begin_search();
        let result = crate::runtime::spawn_blocking(move || {
            index.search_with_generation(&query, limit, generation)
        })
        .await
        .map_err(|error| join_error("file search task failed", error));
        perf::finish(timer, "search_files", || match &result {
            Ok(response) => format!(
                "queryLength={query_length};results={};pathBrowse={}",
                response.items.len(),
                response.path_browse
            ),
            Err(_) => format!("queryLength={query_length};error=true"),
        });
        result
    }

    pub fn rebuild_file_index(&self) {
        self.file_index.rebuild();
    }

    pub async fn file_index_status(&self) -> Result<catalog::types::FileSearchResponse, String> {
        let index = self.file_index.clone();
        crate::runtime::spawn_blocking(move || index.status_response())
            .await
            .map_err(|error| join_error("file index status task failed", error))
    }

    pub async fn get_file_thumbnails(
        &self,
        requests: Vec<(String, Option<catalog::FileStamp>)>,
    ) -> Vec<catalog::Thumbnail> {
        crate::runtime::spawn_blocking(move || catalog::file_thumbnails(requests))
            .await
            .unwrap_or_default()
    }

    pub async fn get_quick_access(&self) -> Vec<catalog::types::QuickAccessEntry> {
        // Known-folder resolution and is_dir checks can block on redirected or
        // network locations; keep the startup path off the UI thread.
        crate::runtime::spawn_blocking(catalog::quick_access)
            .await
            .unwrap_or_default()
    }

    /// The file rows whose file is gone.
    pub async fn gone_paths(&self, paths: Vec<String>) -> Vec<String> {
        crate::runtime::spawn_blocking(move || catalog::search::gone_paths(paths)).await.unwrap_or_default()
    }

    pub async fn existing_paths(&self, paths: Vec<String>) -> Vec<String> {
        crate::runtime::spawn_blocking(move || filter_existing_paths(paths))
            .await
            .unwrap_or_default()
    }

    pub async fn perform_power_action(&self, action: String) -> Result<(), String> {
        crate::runtime::spawn_blocking(move || power::perform(&action))
            .await
            .map_err(|error| join_error("power action task failed", error))?
    }

    pub async fn set_power_plan(&self, guid: String) -> Result<(), String> {
        crate::runtime::spawn_blocking(move || power::set_active(&guid))
            .await
            .map_err(|error| join_error("power plan task failed", error))?
    }

    pub async fn get_taskbar_settings(
        &self,
    ) -> Result<taskbar_customization::TaskbarSettings, String> {
        crate::runtime::spawn_blocking(taskbar_customization::settings)
            .await
            .map_err(|error| join_error("taskbar settings task failed", error))?
    }

    pub fn set_taskbar_thickness(&self, value: String) -> Result<(), String> {
        taskbar_customization::set_thickness(&value)
    }

    pub fn set_taskbar_auto_hide(&self, enabled: bool) -> Result<(), String> {
        taskbar_customization::set_auto_hide(enabled)
    }

    pub fn set_taskbar_combine_buttons(&self, value: String) -> Result<(), String> {
        taskbar_customization::set_combine_buttons(&value)
    }

    pub fn set_taskbar_scroll_volume(&self, enabled: bool) {
        audio_hook::set_enabled(enabled);
    }

    /// Pushes the accent preset to the native volume OSD so its level bar stays
    /// in family with the palette accent.
    pub fn set_osd_accent(&self, accent: String) {
        audio_osd::set_accent(&accent);
    }

    pub async fn set_custom_start_icon(&self, base64_png: String) -> Result<(), String> {
        crate::runtime::spawn_blocking(move || {
            taskbar_customization::set_custom_start_icon(&base64_png)
        })
        .await
        .map_err(|error| join_error("taskbar icon task failed", error))?
    }

    pub async fn select_custom_start_icon(&self, id: String) -> Result<(), String> {
        crate::runtime::spawn_blocking(move || taskbar_customization::select_custom_start_icon(&id))
            .await
            .map_err(|error| join_error("taskbar icon selection task failed", error))?
    }

    pub async fn remove_custom_start_icon(&self, id: String) -> Result<(), String> {
        crate::runtime::spawn_blocking(move || taskbar_customization::remove_custom_start_icon(&id))
            .await
            .map_err(|error| join_error("taskbar icon removal task failed", error))?
    }

    pub async fn set_taskbar_start_icon(&self, value: String) -> Result<(), String> {
        crate::runtime::spawn_blocking(move || taskbar_customization::set_start_icon(&value))
            .await
            .map_err(|error| join_error("taskbar icon mode task failed", error))?
    }

    pub fn get_system_theme(&self) -> String {
        match theme::apps_light() {
            Some(true) => "light".to_string(),
            _ => "dark".to_string(),
        }
    }

    fn apply_startup_shortcut(&'static self, combo: String) {
        let generation = self.shortcut_generation.load(Ordering::Acquire);
        crate::runtime::spawn(async move {
            if self.shortcut_generation.load(Ordering::Acquire) != generation {
                return;
            }
            let first_attempt = {
                let attempt_combo = combo.clone();
                crate::runtime::spawn_blocking(move || {
                    self.apply_shortcut_if_current(&attempt_combo, generation)
                })
                .await
            };
            if matches!(first_attempt, Ok(Ok(()))) || combo != WIN_SHORTCUT {
                return;
            }

            let mut attempts = 0;
            while attempts < STARTUP_SHELL_RETRY_ATTEMPTS {
                crate::runtime::sleep(STARTUP_SHELL_RETRY_DELAY).await;
                if self.shutting_down.load(Ordering::Acquire)
                    || self.shortcut_generation.load(Ordering::Acquire) != generation
                {
                    return;
                }
                // The Win mode needs Explorer's taskbar; until it exists an
                // attempt would only write and delete the bridge library.
                // Explorer can be missing for longer than the retries (a
                // stopped shell that the user starts again): wait for it,
                // and count only the attempts made while it runs.
                if !crate::shell_bridge::shell_windows_ready() {
                    continue;
                }
                attempts += 1;
                let retry_combo = combo.clone();
                let result = crate::runtime::spawn_blocking(move || {
                    self.apply_shortcut_if_current(&retry_combo, generation)
                })
                .await;
                if matches!(result, Ok(Ok(()))) {
                    return;
                }
            }
            if !self.shutting_down.load(Ordering::Acquire)
                && self.shortcut_generation.load(Ordering::Acquire) == generation
            {
                crate::host::emit(crate::host::CoreEvent::WinModeFailed(
                    "Explorer taskbar integration was unavailable during startup".to_string(),
                ));
            }
        });
    }

    /// Applies a global shortcut. The new binding is activated and proven
    /// BEFORE the old one is released; on any failure the previous shortcut
    /// stays active and an error is returned. State is only updated on success.
    fn apply_shortcut_if_current(&self, combo: &str, generation: u64) -> Result<(), String> {
        validate_shortcut(combo)?;
        let host = crate::host::get().ok_or("the app host is not installed")?;
        let mut prev = self.shortcut.lock().map_err(|e| e.to_string())?;
        if self.shutting_down.load(Ordering::Acquire)
            || self.shortcut_generation.load(Ordering::Acquire) != generation
        {
            return Err("shortcut request was superseded".to_string());
        }
        if *prev == combo {
            return Ok(());
        }
        let release_previous = |prev: &str| {
            if !prev.is_empty() && prev != WIN_SHORTCUT {
                host.unregister_shortcut(prev);
            }
        };

        if combo == WIN_SHORTCUT {
            // Standalone Win mode uses the native hook rather than a
            // registration. If the hook later fails, it self-disables and the
            // UI is notified.
            let provider_suppression = start_menu::enable()?;
            win_key::set_provider_suppression(provider_suppression);
            if let Err(error) = win_key::set_enabled(true) {
                win_key::set_provider_suppression(false);
                let _ = start_menu::restore();
                return Err(error);
            }
            release_previous(&prev);
            *prev = combo.to_string();
            Ok(())
        } else {
            // Register the new combo first; only release the old one after
            // success, and never touch the hook unless everything worked.
            host.register_shortcut(combo)?;
            if let Err(error) = win_key::set_enabled(false) {
                host.unregister_shortcut(combo);
                return Err(error);
            }
            if let Err(error) = start_menu::restore() {
                let _ = win_key::set_enabled(true);
                host.unregister_shortcut(combo);
                return Err(error);
            }
            win_key::set_provider_suppression(false);
            release_previous(&prev);
            *prev = combo.to_string();
            Ok(())
        }
    }

    pub async fn set_shortcut(&'static self, combo: String) -> Result<(), String> {
        validate_shortcut(&combo)?;
        let generation = self.shortcut_generation.fetch_add(1, Ordering::AcqRel) + 1;
        crate::runtime::spawn_blocking(move || self.apply_shortcut_if_current(&combo, generation))
            .await
            .map_err(|error| join_error("shortcut task failed", error))?
    }

    pub fn load_state(&self) -> Result<serde_json::Value, String> {
        Ok(load_state_value()?.unwrap_or(serde_json::Value::Null))
    }

    /// Persists settings atomically after validating every value.
    pub fn save_state(&self, state: serde_json::Value) -> Result<(), String> {
        validate_state(&state)?;
        let mut value = state;
        value["version"] = serde_json::json!(STATE_VERSION);
        let dir = crate::host::data_dir();
        persist_state_value(&dir, &value)
    }

    /// Tears down interception before exit. Tearing down the Win-key bridge can
    /// take up to two seconds (pump stop handshake); call it off the UI thread.
    pub fn teardown_for_exit(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.shortcut_generation.fetch_add(1, Ordering::AcqRel);
        let _shortcut_guard = self.shortcut.lock().ok();
        audio_hook::set_enabled(false);
        taskbar::release_on_exit();
        let _ = win_key::set_enabled(false);
        let _ = start_menu::restore();
        win_key::set_provider_suppression(false);
        drop(_shortcut_guard);
        // Last: the snapshot is a write of about 100 MB, and the shell hooks
        // above must be released first.
        self.file_index.flush_for_exit();
    }
}

fn schedule_startup_taskbar_alignment() {
    crate::runtime::spawn(async move {
        // A launch at sign-in can come before Explorer's taskbar exists.
        for _ in 0..STARTUP_SHELL_RETRY_ATTEMPTS {
            if crate::shell_bridge::shell_windows_ready() {
                break;
            }
            crate::runtime::sleep(STARTUP_SHELL_RETRY_DELAY).await;
        }
        crate::runtime::sleep(STARTUP_ALIGNMENT_DELAY).await;
        let _ = crate::runtime::spawn_blocking(move || {
            if let Err(error) = taskbar_alignment::reapply_current() {
                crate::logs::error("apply the taskbar alignment once Explorer runs", &error);
            }
        })
        .await;
    });
}

pub fn filter_existing_paths(paths: Vec<String>) -> Vec<String> {
    paths
        .into_iter()
        .take(64)
        .filter(|value| value.len() <= 4096)
        .filter(|value| {
            let path = Path::new(value);
            path.is_absolute() && path.exists()
        })
        .collect()
}


/// Reads persisted state and performs the one-time 0.3.3 shortcut migration.
/// Version 2 settings are preserved except for the shortcut, which the 0.3.3
/// installer contract intentionally changes to the new Win default.
pub fn load_state_value() -> Result<Option<serde_json::Value>, String> {
    let dir = crate::host::data_dir();
    let path = dir.join("prism.json");
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("failed to read state: {e}"))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("corrupt state file: {e}"))?;
    let Some((value, migrated)) = migrate_state_value(value)? else {
        return Ok(None);
    };
    if migrated {
        persist_state_value(&dir, &value)?;
    }
    Ok(Some(value))
}


pub fn persist_state_value(dir: &Path, value: &serde_json::Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    crate::win32::write_atomic(&dir.join("prism.json"), text.as_bytes()).map_err(|error| match error {
        WriteError::Folder(e) => format!("failed to create data dir: {e}"),
        WriteError::Create(e) | WriteError::Write(e) => format!("failed to save state: {e}"),
        WriteError::Replace(e) => format!("failed to commit state: {e}"),
    })
}
