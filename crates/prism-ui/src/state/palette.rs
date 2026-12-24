//! Palette state (`src/state/palette.tsx`): the query, the backend sources,
//! the derived sections, the selection, and running results.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{App, AppContext, Context, Entity, EventEmitter, Task, Timer};
use prism_core::catalog::THUMBNAIL_BATCH_CAP;
use prism_core::catalog::search::MAX_LIMIT as MAX_FILE_RESULTS;
use prism_core::query::AppList;

use crate::features::palette::apps::PaletteApps;
use crate::features::palette::phase1::Phase1Rows;
use crate::features::palette::sections::{
    BuiltSections, PaletteSources, Section, build_sections, file_row, history_file_path, is_clipboard_kind,
    quick_access_palette_item,
};
use crate::lib::bridge::{self, BackendEvent, FileStamp, Thumbnail};
use crate::lib::icon_images;
use crate::lib::launch_gate::LaunchGate;
use crate::lib::row_detail::confirm_prompt;
use crate::lib::types::{
    FileEntry, FileSearchError, FileSearchErrorKind, FileSearchResponse, PaletteIcon, PaletteItem,
    PowerPlanHit, QuickAccessEntry, RowAction, VolumeCoverage, VolumeState,
};
use crate::state::app::{AppEvent, AppState, ToastKind, app_state};

/// Bounds the retained thumbnail data URLs; the palette lives for weeks. It
/// holds a full result list and the recent rows: a smaller cache evicted the
/// images of a long list and fetched them again on each page.
const THUMBNAIL_CACHE_LIMIT: usize = MAX_FILE_RESULTS + 128;
/// File results per page: the first request asks for one page, and each
/// scroll to the end of the list asks for one more. A page is three screens:
/// the list asks for the next one a screen before its end.
const FILE_PAGE: usize = 30;
/// Rows from the end of the list at which keyboard selection loads the next page.
const LOAD_MORE_ROWS: usize = 5;
const POWER_PLAN_QUERY_DELAY_MS: u64 = 50;
/// How long after the last key the file rows out of view are checked on disk.
const FILE_CHECK_DELAY_MS: u64 = 150;
/// How long the list of the last query stays while the Phase 1 reply of a new
/// query is on its way. The reply takes a few ms; this bounds a slow backend.
const PHASE1_WAIT_MS: u64 = 150;
/// The rows that get previews before the view reports the rows it shows.
const ROWS_BEFORE_PAINT: Range<usize> = 0..12;

struct ThumbEntry {
    image: Option<Arc<str>>,
    /// The file version that each entry was read from (`None`: unreadable).
    stamp: Option<FileStamp>,
    /// True when the file may have changed since it was cached: still shown,
    /// and re-checked against its stamp when its row is visible.
    stale: bool,
    seq: u64,
}

/// LRU thumbnail cache backed by shared `Arc<str>` keys and data URLs;
/// a cached `None` marks a known-iconless file.
#[derive(Default)]
struct ThumbnailCache {
    entries: HashMap<Arc<str>, ThumbEntry>,
    next_seq: u64,
}

impl ThumbnailCache {
    /// Returns true when the cached value changed.
    fn remember(&mut self, path: &str, stamp: Option<FileStamp>, thumbnail: Option<String>) -> bool {
        let image: Option<Arc<str>> = thumbnail.filter(|s| !s.is_empty()).map(Arc::from);
        self.next_seq += 1;
        let seq = self.next_seq;
        if let Some(existing) = self.entries.get_mut(path) {
            let changed = existing.image.as_deref() != image.as_deref();
            existing.image = image;
            existing.stamp = stamp;
            existing.stale = false;
            existing.seq = seq;
            return changed;
        }
        self.entries.insert(Arc::from(path), ThumbEntry { image, stamp, stale: false, seq });
        if self.entries.len() > THUMBNAIL_CACHE_LIMIT {
            // Evict the oldest 64 entries in one pass for O(1) amortized insertions.
            let target_keep = THUMBNAIL_CACHE_LIMIT.saturating_sub(64);
            let drop_count = self.entries.len().saturating_sub(target_keep);
            if drop_count > 0 {
                let mut seqs: Vec<u64> = self.entries.values().map(|e| e.seq).collect();
                let (_, &mut cutoff, _) = seqs.select_nth_unstable(drop_count - 1);
                self.entries.retain(|_, entry| entry.seq > cutoff);
            }
        }
        true
    }

    /// The file still has `stamp`: the entry is current again. A stamp that
    /// is not the entry's any more (the entry was read again since the
    /// check was asked for) proves nothing.
    fn confirm(&mut self, path: &str, stamp: Option<FileStamp>) {
        if let Some(entry) = self.entries.get_mut(path)
            && entry.stamp == stamp
        {
            entry.stale = false;
        }
    }

    fn get(&self, path: &str) -> Option<Arc<str>> {
        self.entries.get(path).and_then(|e| e.image.clone())
    }

    fn has(&self, path: &str) -> bool {
        self.entries.contains_key(path)
    }

    fn is_fresh(&self, path: &str) -> bool {
        self.entries.get(path).is_some_and(|e| !e.stale)
    }

    /// The stamp to send with a check of a cached entry.
    fn stamp(&self, path: &str) -> Option<FileStamp> {
        self.entries.get(path).and_then(|e| e.stamp)
    }

    fn mark_stale(&mut self) {
        for entry in self.entries.values_mut() {
            entry.stale = true;
        }
    }

    /// Drops transient search thumbnails when the palette hides, keeping only
    /// paths referenced by recent history so idle memory stays low.
    fn trim_to_paths(&mut self, keep: &HashSet<&str>) {
        self.entries.retain(|path, _| keep.contains(path.as_ref()));
        self.entries.shrink_to(keep.len().max(16));
    }
}

/// What a file-index update asks the palette to read again. A later level
/// includes the earlier ones.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum IndexUpdate {
    #[default]
    None,
    /// Only the status (ready, indexing, coverage) may have changed.
    Status,
    /// Entries that a search can return changed.
    Content,
}

/// Volume status fields that matter to the rendered UI.
fn same_volume_coverage(current: &[VolumeCoverage], next: &[VolumeCoverage]) -> bool {
    current.len() == next.len()
        && current
            .iter()
            .zip(next)
            .all(|(a, b)| a.drive == b.drive && a.state == b.state && a.indexed_count == b.indexed_count)
}

/// What the views show of the state beside the rows and the selection.
#[derive(Debug, Default, PartialEq)]
struct Shown {
    list_query: String,
    files_busy: bool,
    file_error: Option<FileSearchError>,
    file_path_browse: bool,
    file_indexing: bool,
    volumes: Vec<VolumeCoverage>,
    apps_loaded: bool,
    apps_error: bool,
}

pub enum PaletteEvent {
    /// The selected index changed (the view keeps it in view).
    SelectionChanged,
}

pub struct PaletteState {
    app: Entity<AppState>,
    /// The file-index updates that arrived while the palette was hidden.
    index_update_pending: IndexUpdate,
    /// The text in the search field.
    pub query: String,
    /// The query that `sections` show. It trails `query` while the Phase 1
    /// reply of a new query is on its way (see `set_query`).
    list_query: String,
    /// Set while the list waits for that reply: shows the list without it
    /// after `PHASE1_WAIT_MS`.
    list_wait: Option<Task<()>>,
    apps: PaletteApps,
    apps_revision: u64,
    apps_request_id: u64,
    pub apps_loaded: bool,
    pub apps_error: bool,
    quick_access: Vec<QuickAccessEntry>,
    file_results: Vec<FileEntry>,
    /// The rows of `file_results` (see `sync_file_rows`).
    file_rows: Vec<Rc<PaletteItem>>,
    /// The file results the current query asks for (grows by `FILE_PAGE`).
    file_limit: usize,
    /// The last reply filled its page: more matches may exist.
    file_more: bool,
    pub volumes: Vec<VolumeCoverage>,
    pub total_indexed: u64,
    file_result_query: String,
    files_searching: bool,
    pub files_error: bool,
    pub file_error: Option<FileSearchError>,
    file_index_ready: bool,
    pub file_indexing: bool,
    file_path_browse: bool,
    phase1: Option<Phase1Rows>,
    power_plans: Vec<PowerPlanHit>,
    /// Whether the file of a row was on disk (see `unchecked_files`), since the
    /// index changed or the search began.
    checked_files: HashMap<String, bool>,
    existing_history_paths: HashSet<String>,
    pub selected: usize,
    selection_target: Option<String>,
    thumbnails: ThumbnailCache,
    thumbnails_in_flight: HashSet<String>,
    /// Counts content updates of the index: a preview reply from before one
    /// may hold an old image.
    thumbnail_epoch: u64,
    /// The rows in view, and the rows within half a view of it (see
    /// [`PaletteState::show_rows`]).
    rows_shown: Range<usize>,
    rows_ahead: Range<usize>,
    file_status_known: bool,
    index_status: (bool, bool),
    // Derived (the useMemo values).
    quick_items: Vec<Rc<PaletteItem>>,
    /// Shared with the view, which reads it on every frame without a copy.
    pub sections: Rc<[Section]>,
    pub flat_items: Vec<Rc<PaletteItem>>,
    /// What the last rebuild showed beside the rows.
    shown: Shown,
    // In-flight requests: replacing a task drops (cancels) the older one, as the
    // request counters in the original ignore stale replies.
    phase1_task: Option<Task<()>>,
    power_task: Option<Task<()>>,
    file_task: Option<Task<()>>,
    status_task: Option<Task<()>>,
    history_paths_task: Option<Task<()>>,
    /// The restart or shut down row that waits for its second press.
    armed: Option<String>,
    /// One launch at a time: repeat presses during a slow launch are ignored.
    launch_gate: LaunchGate,
    _subscriptions: Vec<gpui::Subscription>,
}

impl EventEmitter<PaletteEvent> for PaletteState {}

impl PaletteState {
    fn apply_index_update(&mut self, update: IndexUpdate, cx: &mut Context<Self>) {
        match update {
            IndexUpdate::None => {}
            IndexUpdate::Status => self.refresh_index_status(cx),
            IndexUpdate::Content => self.refresh_after_index_update(cx),
        }
    }

    fn refresh_after_index_update(&mut self, cx: &mut Context<Self>) {
        self.index_update_pending = IndexUpdate::None;
        // Replies started before the update may hold old images: drop them.
        self.thumbnail_epoch += 1;
        self.thumbnails.mark_stale();
        self.thumbnails_in_flight.clear();
        // A refresh may have flipped ready/indexing; re-query the status.
        self.file_status_known = false;
        self.status_task = None;
        self.validate_history_paths(cx);
        self.search_files(cx);
        self.rebuild(cx);
    }

    /// An update that changed no entry (build churn in excluded folders, a
    /// start from the snapshot): reads the status only, and the results and
    /// previews stay. A change of ready or indexing can change what a search
    /// answers, so it refreshes the results too.
    fn refresh_index_status(&mut self, cx: &mut Context<Self>) {
        self.index_update_pending = IndexUpdate::None;
        self.status_task = Some(cx.spawn(async move |this, cx| {
            match bridge::file_index_status().await {
                Ok(response) => {
                    let _ = this.update(cx, |this, cx| {
                        let state_changed =
                            !this.file_status_known || (response.ready, response.indexing) != this.index_status;
                        let coverage_changed = !same_volume_coverage(&this.volumes, &response.volumes)
                            || this.total_indexed != response.total_indexed;
                        this.apply_file_status(&response);
                        if state_changed {
                            this.refresh_after_index_update(cx);
                        } else if coverage_changed {
                            this.rebuild(cx);
                        }
                    });
                }
                Err(error) => eprintln!("Prism could not read the file index status: {error}"),
            }
        }));
    }

    /// The files may have changed while nobody looked (the palette was
    /// hidden, or another app had the focus): each cached preview is checked
    /// against its file when its row shows. The journal reports no edit in
    /// place, so an index update alone would miss one.
    fn revalidate_thumbnails(&mut self, cx: &mut Context<Self>) {
        self.thumbnails.mark_stale();
        self.request_visible_thumbnails(cx);
    }
}

impl PaletteState {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let app = app_state(cx);
        let app_sub = cx.subscribe(&app, |this, _, event: &AppEvent, cx| match event {
            AppEvent::SettingsChanged { .. } => {
                this.rederive_inputs(cx);
                this.rebuild(cx);
            }
            AppEvent::HistoryChanged => {
                this.validate_history_paths(cx);
                this.rebuild(cx);
            }
            AppEvent::OpenSettingsChanged => {}
        });
        let events = bridge::event_hub(cx);
        let event_sub = cx.subscribe(&events, |this, _, event: &BackendEvent, cx| match event {
            // The native index refreshes when a shortcut or install folder shows up
            // after the process started. Pull the new list and rerun the open query.
            BackendEvent::AppsUpdated => {
                this.apps_request_id += 1;
                let req = this.apps_request_id;
                cx.spawn(async move |this, cx| {
                    let result = bridge::get_apps().await;
                    let _ = this.update(cx, |this, cx| {
                        if this.apps_request_id != req {
                            return;
                        }
                        match result {
                            Ok(list) => {
                                this.set_apps(list);
                                this.apps_error = false;
                                this.apps_loaded = true;
                                this.apps_revision += 1;
                                this.query_phase1(cx);
                            }
                            Err(_) => this.apps_error = true,
                        }
                        this.rebuild(cx);
                    });
                })
                .detach();
            }
            BackendEvent::FileIndexUpdated { content } => {
                // The index reports changes at most every 2 s. While the
                // palette is hidden nobody sees the refresh: defer it to the
                // next open instead of re-validating and re-querying each time.
                // "Open" is the toggle state: the window shows one task after
                // the open, and an update in between must not be deferred.
                let update = if *content { IndexUpdate::Content } else { IndexUpdate::Status };
                let shell = bridge::shell(cx);
                if shell.palette_held_open() || shell.is_window_visible(cx) {
                    this.apply_index_update(update, cx);
                } else {
                    this.index_update_pending = this.index_update_pending.max(update);
                }
            }
            BackendEvent::Toggle { open: true } => {
                this.apply_index_update(this.index_update_pending, cx);
                this.revalidate_thumbnails(cx);
            }
            BackendEvent::Toggle { open: false } => {
                let app = this.app.read(cx);
                let keep: HashSet<&str> =
                    app.history.iter().filter_map(|entry| history_file_path(&entry.id)).collect();
                this.thumbnails.trim_to_paths(&keep);
            }
            BackendEvent::WindowFocused(true) => {
                this.validate_history_paths(cx);
                this.revalidate_thumbnails(cx);
            }
            _ => {}
        });
        let mut this = Self {
            app,
            query: String::new(),
            list_query: String::new(),
            list_wait: None,
            apps: PaletteApps::default(),
            apps_revision: 0,
            apps_request_id: 0,
            apps_loaded: false,
            apps_error: false,
            quick_access: Vec::new(),
            file_results: Vec::new(),
            file_rows: Vec::new(),
            file_limit: FILE_PAGE,
            file_more: false,
            volumes: Vec::new(),
            total_indexed: 0,
            file_result_query: String::new(),
            files_searching: false,
            files_error: false,
            file_error: None,
            file_index_ready: false,
            index_update_pending: IndexUpdate::None,
            file_indexing: true,
            file_path_browse: false,
            phase1: None,
            power_plans: Vec::new(),
            checked_files: HashMap::new(),
            existing_history_paths: HashSet::new(),
            selected: 0,
            selection_target: None,
            thumbnails: ThumbnailCache::default(),
            thumbnails_in_flight: HashSet::new(),
            thumbnail_epoch: 0,
            rows_shown: ROWS_BEFORE_PAINT,
            rows_ahead: ROWS_BEFORE_PAINT,
            file_status_known: false,
            index_status: (false, true),
            quick_items: Vec::new(),
            sections: Rc::from(Vec::new()),
            flat_items: Vec::new(),
            shown: Shown::default(),
            phase1_task: None,
            power_task: None,
            file_task: None,
            status_task: None,
            history_paths_task: None,
            armed: None,
            launch_gate: LaunchGate::default(),
            _subscriptions: vec![app_sub, event_sub],
        };
        this.load_initial(cx);
        this.search_files(cx);
        this.validate_history_paths(cx);
        this.rebuild(cx);
        this
    }

    fn load_initial(&mut self, cx: &mut Context<Self>) {
        self.apps_request_id += 1;
        let req = self.apps_request_id;
        cx.spawn(async move |this, cx| {
            let result = bridge::get_apps().await;
            let _ = this.update(cx, |this, cx| {
                if this.apps_request_id != req {
                    return;
                }
                match result {
                    Ok(list) => {
                        this.set_apps(list);
                        this.apps_error = false;
                    }
                    Err(_) => this.apps_error = true,
                }
                this.apps_loaded = true;
                this.rebuild(cx);
            });
        })
        .detach();
        cx.spawn(async move |this, cx| {
            match bridge::get_quick_access().await {
                Ok(items) => {
                    let _ = this.update(cx, |this, cx| {
                        this.quick_access = items;
                        this.rederive_inputs(cx);
                        this.rebuild(cx);
                    });
                }
                Err(error) => eprintln!("Prism could not load Quick Access folders: {error}"),
            }
        })
        .detach();
    }

    fn set_apps(&mut self, list: Arc<AppList>) {
        self.apps = PaletteApps::new(list);
    }

    /// Recomputes the memoized inputs that depend on settings.
    fn rederive_inputs(&mut self, cx: &mut Context<Self>) {
        let settings = self.app.read(cx).settings.clone();
        let entries_by_kind: HashMap<&str, &QuickAccessEntry> =
            self.quick_access.iter().map(|entry| (entry.kind.as_str(), entry)).collect();
        self.quick_items = settings
            .quick_access
            .iter()
            .filter_map(|kind| entries_by_kind.get(kind.as_str()))
            .map(|entry| Rc::new(quick_access_palette_item(entry)))
            .collect();
    }

    pub fn apps(&self) -> &PaletteApps {
        &self.apps
    }

    /// Makes the rows of the file results. A result that has its row keeps it.
    fn sync_file_rows(&mut self) {
        let mut last = std::mem::take(&mut self.file_rows).into_iter();
        let is_row_of = |row: &PaletteItem, entry: &FileEntry| {
            row.is_directory == entry.is_directory
                && row.path() == Some(entry.path.as_str())
                && entry.thumbnail.is_none()
        };
        let rows = self.file_results.iter().map(|entry| {
            last.next().filter(|row| is_row_of(row, entry)).unwrap_or_else(|| Rc::new(file_row(entry)))
        });
        self.file_rows = rows.collect();
    }

    /// The query of the shown list. It can trail the search field for a few ms.
    pub fn list_query(&self) -> &str {
        &self.list_query
    }

    pub fn files_busy(&self) -> bool {
        self.files_searching || (!self.file_path_browse && !self.file_index_ready && self.file_indexing)
    }

    pub fn path_browsing(&self) -> bool {
        self.file_path_browse
    }

    /// Rebuilds the sections (the `buildSections` memo) and runs the effects
    /// that depend on the flat list.
    ///
    /// While the list waits for the Phase 1 reply of a new query, the list of
    /// the last query stays as it is: `show_query` rebuilds when the reply
    /// comes. A list built before it lacks the Phase 1 rows (settings, tools,
    /// windows, ranked apps), and they would vanish and come back on each key.
    pub fn rebuild(&mut self, cx: &mut Context<Self>) {
        if self.list_wait.is_some() {
            return;
        }
        // More results of the typed query can put rows above the selected one.
        // A selection that the user moved stays on its item. The first row is
        // the answer to the query, so it stays the first row. In the idle list
        // the place counts: a pinned or removed item must not take it along.
        let kept = (self.selected > 0 && self.list_query == self.query && !self.query.trim().is_empty())
            .then(|| self.flat_items.get(self.selected).map(|item| item.id.clone()))
            .flatten();
        self.list_query.clone_from(&self.query);
        self.sync_file_rows();
        // While the next file search runs, the rows of the last one stay, for
        // the same reason.
        let file_result_query = if self.files_searching {
            self.query.trim().to_lowercase()
        } else {
            self.file_result_query.clone()
        };
        let app = self.app.read(cx);
        let settings = &app.settings;
        let lookup_thumb = |path: &str| self.thumbnails.get(path);
        let sources = PaletteSources {
            query: &self.query,
            apps: &self.apps,
            quick_items: &self.quick_items,
            quick_access_collapsed: settings.quick_access_collapsed,
            app_groups: &settings.app_groups,
            section_order: Some(&settings.section_order),
            pinned_app_ids: &settings.pinned_apps,
            history: &app.history,
            existing_history_paths: &self.existing_history_paths,
            file_thumbnail: &lookup_thumb,
            file_rows: &self.file_rows,
            file_result_query: &file_result_query,
            file_path_browse: self.file_path_browse,
            files_busy: self.files_busy(),
            files_error: self.files_error,
            file_indexing: Some(self.file_indexing || self.volumes.iter().any(|v| v.state == VolumeState::Indexing)),
            file_index_ready: Some(self.file_index_ready || self.volumes.iter().any(|v| v.state == VolumeState::Ready)),
            phase1: self.phase1.as_ref(),
            power_plans: &self.power_plans,
        };
        let BuiltSections { sections, flat_items } = build_sections(&sources);
        let shown = Shown {
            list_query: self.list_query.clone(),
            files_busy: self.files_busy(),
            file_error: self.file_error.clone(),
            file_path_browse: self.file_path_browse,
            file_indexing: self.file_indexing,
            // The footer names them only while they are indexed.
            volumes: if self.file_indexing { self.volumes.clone() } else { Vec::new() },
            apps_loaded: self.apps_loaded,
            apps_error: self.apps_error,
        };
        // Most updates of the file index and most late replies change nothing
        // in view: then the last frame is still right.
        let changed = shown != self.shown || *sections != *self.sections;
        if changed {
            self.shown = shown;
            self.sections = sections.into();
            self.flat_items = flat_items;
            if self.list_query.is_empty() {
                // The rows that the next opening shows first.
                let icons = self.flat_items.iter().take(ROWS_BEFORE_PAINT.end).filter_map(|item| match &item.icon {
                    PaletteIcon::App { icon, .. } => icon.as_ref(),
                    _ => None,
                });
                icon_images::warm(icons);
            }
        }
        self.request_visible_thumbnails(cx);

        // Clamp the selection to the list, then honor a pending selection target.
        let place = kept.and_then(|id| self.flat_items.iter().position(|item| item.id == id)).unwrap_or(self.selected);
        let clamped = place.min(self.flat_items.len().saturating_sub(1));
        if clamped != self.selected {
            self.selected = clamped;
            cx.emit(PaletteEvent::SelectionChanged);
        }
        if let Some(target) = self.selection_target.clone()
            && let Some(index) = self.flat_items.iter().position(|item| item.id == target)
        {
            self.selection_target = None;
            self.selected = index;
            cx.emit(PaletteEvent::SelectionChanged);
        }
        if changed {
            cx.notify();
        }
    }

    /// Shows the list of the typed query, with what has arrived for it.
    fn show_query(&mut self, cx: &mut Context<Self>) {
        self.list_wait = None;
        self.rebuild(cx);
    }

    fn validate_history_paths(&mut self, cx: &mut Context<Self>) {
        let paths: Vec<String> = self
            .app
            .read(cx)
            .history
            .iter()
            .filter_map(|entry| history_file_path(&entry.id).map(str::to_owned))
            .collect();
        // Keep the previous rows mounted while re-validating so the Recent
        // section doesn't blink out on every window focus.
        if paths.is_empty() {
            self.history_paths_task = None;
            if !self.existing_history_paths.is_empty() {
                self.existing_history_paths.clear();
                self.rebuild(cx);
            }
            return;
        }
        self.history_paths_task = Some(cx.spawn(async move |this, cx| {
            match bridge::existing_paths(paths).await {
                Ok(existing) => {
                    let _ = this.update(cx, |this, cx| {
                        this.existing_history_paths = existing.into_iter().collect();
                        this.rebuild(cx);
                    });
                }
                Err(error) => eprintln!("Prism could not check recent file paths: {error}"),
            }
        }));
    }

    fn query_phase1(&mut self, cx: &mut Context<Self>) {
        let search_text = self.query.trim().to_owned();
        if search_text.is_empty() {
            self.phase1_task = None;
            self.phase1 = None;
            return;
        }
        self.phase1_task = Some(cx.spawn(async move |this, cx| {
            let result = bridge::query_phase1(search_text).await;
            let _ = this.update(cx, |this, cx| {
                this.phase1 = result.ok().filter(|response| !response.query.is_empty()).map(Phase1Rows::new);
                this.show_query(cx);
            });
        }));
    }

    fn query_power_plans(&mut self, cx: &mut Context<Self>) {
        let search_text = self.query.trim().to_owned();
        self.power_plans.clear();
        if search_text.is_empty() {
            self.power_task = None;
            return;
        }
        self.power_task = Some(cx.spawn(async move |this, cx| {
            Timer::after(Duration::from_millis(POWER_PLAN_QUERY_DELAY_MS)).await;
            let result = bridge::query_power_plans(search_text).await;
            let _ = this.update(cx, |this, cx| {
                // Most queries match no plan: the list is as `set_query` left
                // it, and a rebuild would paint the same frame again.
                let plans = result.unwrap_or_default();
                if this.power_plans != plans {
                    this.power_plans = plans;
                    this.rebuild(cx);
                }
            });
        }));
    }

    /// Re-queries the power plans for a submitted query (after a plan change).
    fn refresh_power_plans(&mut self, search_text: String, cx: &mut Context<Self>) -> Task<Result<(), String>> {
        self.power_task = None;
        if search_text.is_empty() {
            self.power_plans.clear();
            return Task::ready(Ok(()));
        }
        cx.spawn(async move |this, cx| {
            let result = bridge::query_power_plans(search_text.clone()).await;
            let _ = this.update(cx, |this, cx| {
                if this.query.trim() == search_text {
                    this.power_plans = result.clone().unwrap_or_default();
                    this.rebuild(cx);
                }
            });
            result.map(|_| ())
        })
    }

    fn apply_file_status(&mut self, response: &FileSearchResponse) {
        self.file_status_known = true;
        self.index_status = (response.ready, response.indexing);
        self.file_index_ready = response.ready;
        self.file_indexing = response.indexing;
        if !same_volume_coverage(&self.volumes, &response.volumes) {
            self.volumes = response.volumes.clone();
        }
        self.total_indexed = response.total_indexed;
    }

    fn search_files(&mut self, cx: &mut Context<Self>) {
        self.run_file_search(false, cx);
    }

    /// Asks the backend for `file_limit` results. A page load (`append`)
    /// keeps the rows already shown and adds the new ones after them: the
    /// backend ranks a candidate pool that grows with the limit, so a larger
    /// reply can rank new rows above rows the user already scrolled past.
    fn run_file_search(&mut self, append: bool, cx: &mut Context<Self>) {
        let search_text = self.query.trim().to_owned();
        let normalized = search_text.to_lowercase();
        if normalized.chars().count() < 2 {
            self.file_results.clear();
            self.checked_files.clear();
            self.file_more = false;
            self.file_result_query = normalized;
            self.files_searching = false;
            self.files_error = false;
            self.file_error = None;
            self.file_path_browse = false;
            // Status is already known and no index refresh happened since - skip
            // the round trip on every backspace/reset.
            let (ready, indexing) = self.index_status;
            if self.file_status_known && ready && !indexing {
                self.file_task = None;
                return;
            }
            self.file_task = Some(cx.spawn(async move |this, cx| {
                match bridge::search_files(String::new(), 1).await {
                    Ok(response) => {
                        let _ = this.update(cx, |this, cx| {
                            this.apply_file_status(&response);
                            this.rebuild(cx);
                        });
                    }
                    Err(error) => eprintln!("Prism could not read the file index status: {error}"),
                }
            }));
            return;
        }

        self.files_searching = true;
        self.files_error = false;
        self.file_error = None;
        let limit = self.file_limit;
        if !append && self.file_result_query == normalized {
            // The same query again: the index changed.
            self.checked_files.clear();
        }
        // Each key searches at once: a search costs less than the frame that
        // shows it. A new key drops this task, and with it the reply and the
        // checks of the query before, so an old reply never replaces newer rows.
        self.file_task = Some(cx.spawn(async move |this, cx| {
            let result = bridge::search_files(search_text, limit).await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(response) => {
                        this.apply_file_status(&response);
                        let mut items = response.items;
                        this.file_more = items.len() >= limit;
                        items.retain(|entry| this.checked_files.get(&entry.path) != Some(&false));
                        let items = if append && this.file_result_query == normalized {
                            let shown: HashSet<String> =
                                this.file_results.iter().map(|entry| entry.path.to_lowercase()).collect();
                            let mut merged = std::mem::take(&mut this.file_results);
                            merged.extend(items.into_iter().filter(|entry| !shown.contains(&entry.path.to_lowercase())));
                            merged.truncate(MAX_FILE_RESULTS);
                            merged
                        } else {
                            items
                        };
                        this.file_result_query = normalized;
                        this.file_path_browse = response.path_browse;
                        this.file_error = response.error.clone();
                        this.files_error = response.error.is_some()
                            || (!response.path_browse && !response.ready && !response.indexing);
                        this.file_results = items;
                    }
                    Err(error) => {
                        this.file_status_known = true;
                        this.index_status = (false, false);
                        this.file_results.clear();
                        this.file_more = false;
                        this.file_result_query = normalized;
                        this.file_index_ready = false;
                        this.file_indexing = false;
                        this.file_path_browse = false;
                        this.file_error = Some(FileSearchError {
                            kind: FileSearchErrorKind::IndexQuery,
                            message: error.to_string(),
                        });
                        this.files_error = true;
                    }
                }
                this.files_searching = false;
                this.rebuild(cx);
            });
            // The rows show at once, and the index is about a second behind the
            // disk: a row whose file is gone leaves the list when its check says
            // so. The rows in view first, the others when no key follows.
            for in_view in [true, false] {
                if !in_view {
                    Timer::after(Duration::from_millis(FILE_CHECK_DELAY_MS)).await;
                }
                let Ok(paths) = this.read_with(cx, |this, _| this.unchecked_files(in_view)) else { return };
                if paths.is_empty() {
                    continue;
                }
                let Ok(gone) = bridge::gone_files(paths.clone()).await else { return };
                let _ = this.update(cx, |this, cx| this.apply_file_checks(paths, &gone, cx));
            }
        }));
    }

    /// The file rows that nobody checked on disk yet: those in view, or all. The
    /// rows of a browsed folder come from the disk.
    fn unchecked_files(&self, in_view: bool) -> Vec<String> {
        if self.file_path_browse {
            return Vec::new();
        }
        let end = self.flat_items.len();
        let shown = self.rows_ahead.start.min(end)..self.rows_ahead.end.min(end);
        let shown: HashSet<&str> =
            self.flat_items[shown].iter().filter_map(|item| item.shell_path.as_deref()).collect();
        self.file_results
            .iter()
            .enumerate()
            // The list can still wait to show new rows: the first ones will be in view.
            .filter(|(index, entry)| !in_view || ROWS_BEFORE_PAINT.contains(index) || shown.contains(entry.path.as_str()))
            .map(|(_, entry)| &entry.path)
            .filter(|path| !self.checked_files.contains_key(*path))
            .cloned()
            .collect()
    }

    /// Takes the rows whose file is gone out of the list. When the index has more
    /// matches, they take the free places.
    fn apply_file_checks(&mut self, checked: Vec<String>, gone: &[String], cx: &mut Context<Self>) {
        self.checked_files.extend(checked.into_iter().map(|path| {
            let on_disk = !gone.contains(&path);
            (path, on_disk)
        }));
        if gone.is_empty() {
            return;
        }
        self.file_results.retain(|entry| !gone.contains(&entry.path));
        self.rebuild(cx);
        self.load_more_files(cx);
    }

    /// The view reports the rows it shows (`shown`) and the rows within half
    /// a view of it (`ahead`), as flat-list indices. Only these rows get
    /// previews: a page holds 50 file rows, and most are never scrolled to.
    pub fn show_rows(&mut self, shown: Range<usize>, ahead: Range<usize>, cx: &mut Context<Self>) {
        if self.rows_shown == shown && self.rows_ahead == ahead {
            return;
        }
        self.rows_shown = shown;
        self.rows_ahead = ahead;
        self.request_visible_thumbnails(cx);
    }

    /// Asks for the previews of the picture rows in view, then of the rows
    /// ahead. A cached preview goes with its stamp: the backend decodes it
    /// again only when the file changed.
    fn request_visible_thumbnails(&mut self, cx: &mut Context<Self>) {
        let (shown, ahead) = (self.rows_shown.clone(), self.rows_ahead.clone());
        let end = self.flat_items.len();
        let order = shown.clone().chain(ahead.start..shown.start.min(ahead.end)).chain(shown.end.max(ahead.start)..ahead.end);
        let mut first: Vec<(String, Option<FileStamp>)> = Vec::new();
        let mut later: Vec<(String, Option<FileStamp>)> = Vec::new();
        for index in order.filter(|&index| index < end) {
            let item = &self.flat_items[index];
            let Some(path) = item.path().filter(|_| item.is_picture()) else { continue };
            // A preview that came with the search reply needs no request.
            let from_reply = matches!(item.icon, PaletteIcon::Image { .. }) && !self.thumbnails.has(path);
            if from_reply
                || self.thumbnails.is_fresh(path)
                || self.thumbnails_in_flight.contains(path)
                || first.iter().chain(&later).any(|(p, _)| p == path)
            {
                continue;
            }
            let request = (path.to_owned(), self.thumbnails.stamp(path));
            if shown.contains(&index) { first.push(request) } else { later.push(request) }
        }
        if first.is_empty() && later.is_empty() {
            return;
        }
        self.thumbnails_in_flight.extend(first.iter().chain(&later).map(|(path, _)| path.clone()));
        let epoch = self.thumbnail_epoch;
        cx.spawn(async move |this, cx| {
            // The rows in view first. The backend answers at most
            // THUMBNAIL_BATCH_CAP paths per call.
            for batch in first.chunks(THUMBNAIL_BATCH_CAP).chain(later.chunks(THUMBNAIL_BATCH_CAP)) {
                let result = bridge::get_file_thumbnails(batch.to_vec()).await;
                let current = this.update(cx, |this, cx| this.apply_thumbnails(epoch, batch, result, cx));
                if !matches!(current, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Stores one preview reply. Returns false when the reply is from before
    /// a content update of the index (the caller stops).
    fn apply_thumbnails(
        &mut self,
        epoch: u64,
        requests: &[(String, Option<FileStamp>)],
        result: Result<Vec<Thumbnail>, String>,
        cx: &mut Context<Self>,
    ) -> bool {
        if epoch != self.thumbnail_epoch {
            return false;
        }
        for (path, _) in requests {
            self.thumbnails_in_flight.remove(path);
        }
        let Ok(replies) = result else { return true };
        let mut changed = false;
        for ((path, sent), reply) in requests.iter().zip(replies) {
            match reply {
                Thumbnail::Unchanged => self.thumbnails.confirm(path, *sent),
                Thumbnail::Read { stamp, image } => {
                    changed |= self.thumbnails.remember(path, stamp, image);
                }
            }
        }
        if changed {
            self.rebuild(cx);
        }
        true
    }

    pub fn set_query(&mut self, next: &str, cx: &mut Context<Self>) {
        self.selection_target = None;
        self.power_plans.clear();
        let changed = self.query != next;
        self.armed = None;
        self.query = next.to_owned();
        if self.selected != 0 {
            self.selected = 0;
            cx.emit(PaletteEvent::SelectionChanged);
        }
        if changed {
            self.file_limit = FILE_PAGE;
            self.query_phase1(cx);
            self.query_power_plans(cx);
            self.search_files(cx);
            if next.trim().is_empty() {
                // The idle list has no Phase 1 part: show it now.
                self.list_wait = None;
            } else if self.list_wait.is_none() {
                // The Phase 1 reply shows the new list. The wait starts at the
                // first key of a burst, so fast typing still updates the list.
                self.list_wait = Some(cx.spawn(async move |this, cx| {
                    Timer::after(Duration::from_millis(PHASE1_WAIT_MS)).await;
                    let _ = this.update(cx, |this, cx| this.show_query(cx));
                }));
            }
            // The selection moved to the first row.
            cx.notify();
        }
        self.rebuild(cx);
    }

    /// True while `id` waits for the press that confirms it.
    pub fn is_armed(&self, id: &str) -> bool {
        self.armed.as_deref() == Some(id)
    }

    pub fn move_selection(&mut self, delta: i32, cx: &mut Context<Self>) {
        self.selection_target = None;
        let next = if self.flat_items.is_empty() {
            0
        } else {
            (self.selected as i64 + delta as i64).clamp(0, self.flat_items.len() as i64 - 1) as usize
        };
        if next != self.selected {
            self.selected = next;
            self.armed = None;
            cx.emit(PaletteEvent::SelectionChanged);
            cx.notify();
        }
        if next + LOAD_MORE_ROWS >= self.flat_items.len() {
            self.load_more_files(cx);
        }
    }

    /// Asks for the next page of file results. Does nothing while a search
    /// runs, after a reply that did not fill its page (no more matches), or at
    /// the cap. The current rows stay, and the reply adds rows after them.
    pub fn load_more_files(&mut self, cx: &mut Context<Self>) {
        let query = self.query.trim().to_lowercase();
        if self.files_searching
            || self.file_result_query != query
            || !self.file_more
            || self.file_limit >= MAX_FILE_RESULTS
        {
            return;
        }
        self.file_limit = (self.file_limit + FILE_PAGE).min(MAX_FILE_RESULTS);
        self.run_file_search(true, cx);
    }

    pub fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selection_target = None;
        if index != self.selected {
            self.selected = index;
            self.armed = None;
            cx.emit(PaletteEvent::SelectionChanged);
            cx.notify();
        }
    }

    /// The selected result of the typed query, not of the list it replaces.
    pub fn selected_item(&mut self, cx: &mut Context<Self>) -> Option<Rc<PaletteItem>> {
        if self.list_wait.is_some() {
            self.show_query(cx);
        }
        self.flat_items.get(self.selected).cloned()
    }

    pub fn run_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(item) = self.selected_item(cx) {
            self.run_item(item, cx);
        }
    }

    pub fn run_item(&mut self, item: Rc<PaletteItem>, cx: &mut Context<Self>) {
        // Restart and shut down close every app: one stray Enter must not do it.
        if confirm_prompt(&item.id).is_some() && !self.is_armed(&item.id) {
            self.armed = Some(item.id.to_string());
            cx.notify();
            return;
        }
        self.armed = None;
        let Some(ticket) = self.launch_gate.try_begin() else { return };
        let submitted_query = self.query.trim().to_owned();
        let query = self.query.clone();
        let clipboard_item = is_clipboard_kind(&item.id);
        let app = self.app.clone();
        cx.spawn(async move |this, cx| {
            let toast = |title: &str, detail: String, kind: ToastKind, cx: &mut gpui::AsyncApp| {
                let title = title.to_owned();
                let _ = app.update(cx, |app, cx| app.show_toast(title, Some(detail), kind, cx));
            };
            if item.is_power_plan() {
                let result = match cx.update(|cx| run_action(item.run.clone(), cx)) {
                    Ok(task) => task.await,
                    Err(error) => Err(error.to_string()),
                };
                // The plan is set: the list refresh below needs no gate.
                drop(ticket);
                if let Err(error) = result {
                    toast("Power plan not changed", error.to_string(), ToastKind::Error, cx);
                    return;
                }
                let current = this.update(cx, |this, _| this.query.trim().to_owned()).unwrap_or_default();
                if current != submitted_query {
                    toast("Power plan changed", item.title.to_string(), ToastKind::Success, cx);
                    return;
                }
                let refresh = this.update(cx, |this, cx| this.refresh_power_plans(submitted_query.clone(), cx));
                let refreshed = match refresh {
                    Ok(task) => task.await,
                    Err(error) => Err(error.to_string()),
                };
                match refreshed {
                    Ok(()) => {
                        let _ = this.update(cx, |this, cx| {
                            if this.query.trim() == submitted_query {
                                this.selection_target = Some(item.id.to_string());
                                this.rebuild(cx);
                            }
                        });
                        toast("Power plan changed", item.title.to_string(), ToastKind::Success, cx);
                    }
                    Err(error) => {
                        toast(
                            "Power plan changed",
                            format!("Could not refresh the list: {}", error),
                            ToastKind::Success,
                            cx,
                        );
                    }
                }
                return;
            }
            let result: Result<(), String> = async {
                let run = cx.update(|cx| run_action(item.run.clone(), cx)).map_err(|e| e.to_string())?;
                run.await
            }
            .await;
            // A fresh palette open resets the gate. Hide only the palette that this launch
            // still owns. The item is open: a failed hide is not a failed open.
            if result.is_ok() && !clipboard_item && ticket.is_current() {
                let hidden = cx.update(|cx| bridge::shell(cx).hide_palette(cx));
                if let Ok(Err(error)) = hidden {
                    eprintln!("Prism could not hide the palette after a launch: {}", error);
                }
            }
            // The launch and hide are done: history and intent writes need no gate.
            drop(ticket);
            match result {
                Ok(()) => {
                    let _ = app.update(cx, |app, cx| {
                        app.push_history(&item.id, item.history_title(), cx);
                        if clipboard_item {
                            let detail = item.toast_detail.as_ref().unwrap_or(&item.title).to_string();
                            app.show_toast("Copied to clipboard", Some(detail), ToastKind::Success, cx);
                        }
                    });
                    if let Some(action_id) = item.id.strip_prefix("action::") {
                        let _ = bridge::accept_intent(query, action_id.to_owned()).await;
                    }
                }
                Err(error) => toast(
                    "Couldn\u{2019}t open item",
                    format!("{}: {}", item.title, error),
                    ToastKind::Error,
                    cx,
                ),
            }
        })
        .detach();
    }

    pub fn run_item_as_admin(&mut self, item: Rc<PaletteItem>, cx: &mut Context<Self>) {
        let Some(action) = item.run_as_admin() else { return };
        let Some(ticket) = self.launch_gate.try_begin() else { return };
        let app = self.app.clone();
        cx.spawn(async move |_, cx| {
            // Same ordering as run_item: elevate while foreground, then hide.
            let result: Result<(), String> = async {
                let run = cx.update(|cx| run_action(action, cx)).map_err(|e| e.to_string())?;
                run.await
            }
            .await;
            if result.is_ok() && ticket.is_current() {
                let hidden = cx.update(|cx| bridge::shell(cx).hide_palette(cx));
                if let Ok(Err(error)) = hidden {
                    eprintln!("Prism could not hide the palette after running as administrator: {error}");
                }
            }
            drop(ticket);
            let _ = app.update(cx, |app, cx| match result {
                Ok(()) => app.push_history(&item.id, item.history_title(), cx),
                Err(error) => app.show_toast(
                    "Could not run as administrator",
                    Some(error.to_string()),
                    ToastKind::Error,
                    cx,
                ),
            });
        })
        .detach();
    }

    pub fn rebuild_index(&mut self, cx: &mut Context<Self>) {
        self.file_indexing = true;
        cx.spawn(async move |this, cx| {
            if let Err(error) = bridge::rebuild_file_index().await {
                eprintln!("Prism could not rebuild the file index: {error}");
                let _ = this.update(cx, |this, cx| {
                    this.file_indexing = false;
                    this.rebuild(cx);
                });
            }
        })
        .detach();
        self.rebuild(cx);
    }

    pub fn retry_file_search(&mut self, cx: &mut Context<Self>) {
        self.search_files(cx);
        self.request_visible_thumbnails(cx);
    }

    pub fn refresh_apps(&mut self, cx: &mut Context<Self>) {
        self.apps_request_id += 1;
        let req = self.apps_request_id;
        self.apps_loaded = false;
        cx.notify();
        let app = self.app.clone();
        cx.spawn(async move |this, cx| {
            let result = bridge::refresh_apps().await;
            let _ = this.update(cx, |this, cx| {
                if this.apps_request_id != req {
                    return;
                }
                match result {
                    Ok(list) => {
                        this.set_apps(list);
                        this.apps_error = false;
                        this.apps_revision += 1;
                        this.query_phase1(cx);
                        let detail = format!("{} found", this.apps.len());
                        app.update(cx, |app, cx| app.show_toast("Apps refreshed", Some(detail), ToastKind::Success, cx));
                    }
                    Err(error) => {
                        this.apps_error = true;
                        app.update(cx, |app, cx| {
                            app.show_toast("Apps not refreshed", Some(error.to_string()), ToastKind::Error, cx)
                        });
                    }
                }
                this.apps_loaded = true;
                this.rebuild(cx);
            });
        })
        .detach();
    }

    pub fn reset(&mut self, cx: &mut Context<Self>) {
        // A fresh open may launch again, even if an older launch never returned.
        self.launch_gate.reset();
        self.set_query("", cx);
        self.selected = 0;
        cx.emit(PaletteEvent::SelectionChanged);
    }
}

/// Runs a row action: the clipboard on the UI thread, backend calls through
/// [`bridge::execute_row_action`] on a background thread.
pub fn run_action(action: RowAction, cx: &mut App) -> Task<Result<(), String>> {
    match action {
        RowAction::None => Task::ready(Ok(())),
        RowAction::Clipboard(text) => {
            bridge::copy_text(&text, cx);
            Task::ready(Ok(()))
        }
        action => cx.background_spawn(async move { bridge::execute_row_action(action) }),
    }
}

#[derive(Clone)]
pub struct PaletteStateHandle(pub Entity<PaletteState>);

impl gpui::Global for PaletteStateHandle {}

pub fn palette_state(cx: &App) -> Entity<PaletteState> {
    cx.global::<PaletteStateHandle>().0.clone()
}

pub fn install(cx: &mut App) -> Entity<PaletteState> {
    let entity = cx.new(PaletteState::new);
    cx.set_global(PaletteStateHandle(entity.clone()));
    entity
}
