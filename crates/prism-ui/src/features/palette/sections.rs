//! The palette's section policy: what results appear, grouped into which
//! sections, in what order, for an empty query and for a search query
//! (`src/features/palette/sections.ts`).
//!
//! Pure decision logic - no GPUI, no state. The palette entity feeds it a
//! `PaletteSources` snapshot and renders whatever sections come back.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui::SharedString;
use prism_core::query::score::{EXACT, MatchClass, Query};

use crate::features::palette::apps::PaletteApps;
use crate::features::palette::phase1::{Phase1Rows, app_hit_palette_item, power_plan_palette_item};
use crate::lib::math::{format_number, is_math_like, try_evaluate};
use crate::lib::search::{search_apps, search_items};
use crate::lib::types::{
    AppEntry, AppGroup, FileEntry, HistoryEntry, LucideIcon, PaletteIcon, PaletteItem, Phase1Hit, PowerPlanHit,
    QuickAccessEntry, RowAction, TileTint, is_elevatable_path,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    pub id: SharedString,
    pub label: SharedString,
    pub items: Vec<Rc<PaletteItem>>,
    pub collapsible: Option<bool>,
    pub collapsed: Option<bool>,
    pub groups: Option<Vec<AppGroupSection>>,
}

impl Section {
    fn new(id: &'static str, label: &'static str, items: Vec<Rc<PaletteItem>>) -> Self {
        Self { id: id.into(), label: label.into(), items, collapsible: None, collapsed: None, groups: None }
    }
}

/// An app collection inside the Apps section; always collapsible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppGroupSection {
    pub group_id: SharedString,
    pub id: SharedString,
    pub label: SharedString,
    pub items: Vec<Rc<PaletteItem>>,
    pub collapsed: bool,
}

/// Everything the section policy may read, in one place.
pub struct PaletteSources<'a> {
    pub query: &'a str,
    pub apps: &'a PaletteApps,
    /// Resolved quick-access items, in user order.
    pub quick_items: &'a [Rc<PaletteItem>],
    pub quick_access_collapsed: bool,
    pub app_groups: &'a [AppGroup],
    pub section_order: Option<&'a [String]>,
    /// `settings.pinnedApps`, in user order. They must not repeat in the Apps section.
    pub pinned_app_ids: &'a [String],
    pub history: &'a [HistoryEntry],
    pub existing_history_paths: &'a HashSet<String>,
    /// Cached thumbnail lookup returning a shared `Arc<str>` data URL.
    pub file_thumbnail: &'a dyn Fn(&str) -> Option<Arc<str>>,
    /// The rows of the file results (`file_row`).
    pub file_rows: &'a [Rc<PaletteItem>],
    pub file_result_query: &'a str,
    pub file_path_browse: bool,
    pub files_busy: bool,
    pub files_error: bool,
    pub file_indexing: Option<bool>,
    pub file_index_ready: Option<bool>,
    /// Backend Phase 1 hits. Used only when `phase1.query` matches `query`.
    pub phase1: Option<&'a Phase1Rows>,
    pub power_plans: &'a [PowerPlanHit],
}

pub struct BuiltSections {
    pub sections: Vec<Section>,
    pub flat_items: Vec<Rc<PaletteItem>>,
}

/// Caps on the displayed rows, not the data limits. The idle view lists every
/// app (no cap), so the user can scroll through all of them.
const RECENT_LIMIT: usize = 5;
const IDLE_QUICK_LIMIT: usize = 6;
const SEARCH_QUICK_LIMIT: usize = 3;
const SEARCH_APPS_LIMIT: usize = 6;

fn truthy(s: Option<&str>) -> Option<&str> {
    s.filter(|s| !s.is_empty())
}

pub fn build_sections(sources: &PaletteSources) -> BuiltSections {
    let PaletteSources {
        query,
        apps,
        quick_items,
        quick_access_collapsed,
        app_groups,
        section_order,
        pinned_app_ids,
        history,
        existing_history_paths,
        file_thumbnail,
        file_rows,
        file_result_query,
        file_path_browse,
        files_busy,
        files_error,
        file_indexing,
        file_index_ready,
        phase1,
        power_plans,
    } = sources;
    let (file_path_browse, files_busy, files_error) = (*file_path_browse, *files_busy, *files_error);
    let normalized = query.trim();
    let search_query = normalized.to_lowercase();
    let mut out: Vec<Section> = Vec::new();

    if normalized.is_empty() {
        let pinned_items: Vec<Rc<PaletteItem>> = pinned_app_ids.iter().filter_map(|id| apps.row(id)).cloned().collect();
        let is_pinned_item = |item: &PaletteItem| {
            item.app_id().is_some_and(|id| pinned_app_ids.iter().any(|pinned| *id == *pinned))
        };
        if !pinned_items.is_empty() {
            out.push(Section::new("pinned", "Pinned", pinned_items));
        }
        let pinned_app_id_set: HashSet<&str> = pinned_app_ids.iter().map(String::as_str).collect();
        let mut recent_items: Vec<Rc<PaletteItem>> = Vec::new();
        for entry in history.iter() {
            let item = rehydrate(entry, apps, existing_history_paths, *file_thumbnail);
            if let Some(item) = item {
                if is_pinned_item(&item) {
                    continue;
                }
                recent_items.push(item);
            }
            if recent_items.len() >= RECENT_LIMIT {
                break;
            }
        }
        if !recent_items.is_empty() {
            out.push(Section::new("recent", "Recent", recent_items));
        }

        if !quick_items.is_empty() {
            let available_quick = quick_items[..quick_items.len().min(IDLE_QUICK_LIMIT)].to_vec();
            out.push(Section {
                collapsible: Some(true),
                collapsed: Some(*quick_access_collapsed),
                ..Section::new(
                    "quick",
                    "Quick Access",
                    if *quick_access_collapsed { Vec::new() } else { available_quick },
                )
            });
        }

        let is_pinned = |row: &Rc<PaletteItem>| row.app_id().is_some_and(|id| pinned_app_id_set.contains(id.as_ref()));
        let unpinned: Vec<&Rc<PaletteItem>> = apps.rows().iter().filter(|row| !is_pinned(row)).collect();
        if let Some(apps_section) = build_apps_section(&unpinned, app_groups, usize::MAX) {
            out.push(apps_section);
        }
    } else {
        let text = Query::new(normalized);
        let mut ranked = RankedSections::default();
        if is_math_like(normalized)
            && let Some(math) = try_evaluate(normalized)
        {
            ranked.push(Place::Top, Section::new("calc", "Calculator", vec![Rc::new(calc_item(math.value))]));
        }

        let phase1 = phase1.filter(|phase1| phase1.answers(normalized));
        // Phase 1 says which apps match. The palette's own search stands in
        // only while its reply is on the way.
        let (app_rows, app_score): (Vec<&Rc<PaletteItem>>, i32) = match phase1 {
            Some(phase1) => (
                phase1
                    .apps
                    .iter()
                    .filter_map(|hit| truthy(hit.app_id.as_deref()).and_then(|id| apps.row(id)))
                    .collect(),
                best_score(&phase1.apps),
            ),
            None => {
                let hits = search_apps(apps.iter(), &text, SEARCH_APPS_LIMIT);
                let score = hits.first().map_or(0, |(_, score)| *score);
                (hits.into_iter().filter_map(|(app, _)| apps.row(&app.app_id)).collect(), score)
            }
        };
        let app_paths: Vec<&str> = app_rows
            .iter()
            .map(|row| row.app_id().and_then(|id| apps.entry(id)).and_then(|entry| entry.path.as_deref()))
            .chain(phase1.iter().flat_map(|phase1| phase1.apps.iter().map(|hit| hit.path.as_deref())))
            .filter_map(truthy)
            .collect();

        let browse_phase1 = phase1.filter(|_| !file_path_browse);
        if let Some(phase1) = browse_phase1 {
            let windows = Section::new("windows", "Open windows", phase1.windows.rows.clone());
            ranked.push(Place::of(phase1.windows.best), windows);
        }

        let power_plan_items: Vec<Rc<PaletteItem>> = match file_path_browse {
            false => power_plans.iter().map(|plan| Rc::new(power_plan_palette_item(plan))).collect(),
            true => Vec::new(),
        };
        let power_plan_picker = power_plans.iter().any(|plan| plan.picker_intent);
        if power_plan_picker {
            ranked.push(Place::of(EXACT), Section::new("power-plans", "Power plans", power_plan_items.clone()));
        }

        let quick_hits = search_items(quick_items, &text, SEARCH_QUICK_LIMIT);
        let quick_score = quick_hits.first().map_or(0, |(_, score)| *score);
        ranked.push(
            Place::of(quick_score),
            Section::new("quick", "Quick Access", quick_hits.into_iter().map(|(item, _)| item.clone()).collect()),
        );

        let file_items: Vec<Rc<PaletteItem>> = if *file_result_query == search_query {
            file_rows
                .iter()
                .filter(|row| {
                    let path = row.path().unwrap_or_default();
                    !app_paths.iter().any(|app| same_without_case(app, path))
                })
                .map(|row| with_preview(row, *file_thumbnail))
                .collect()
        } else {
            Vec::new()
        };
        if file_path_browse {
            ranked.push(Place::Top, Section::new("files", "Folder Contents", file_items.clone()));
        }

        if let Some(apps_section) = build_apps_section(&app_rows, app_groups, SEARCH_APPS_LIMIT) {
            ranked.push(Place::of(app_score), apps_section);
        } else if let Some(phase1) = phase1 {
            // Apps that Phase 1 knows and the palette's list does not have yet.
            let items = phase1.apps.iter().filter_map(|hit| app_hit_palette_item(hit).map(Rc::new));
            ranked.push(Place::of(app_score), Section::new("apps", "Apps", items.take(SEARCH_APPS_LIMIT).collect()));
        }
        if let Some(phase1) = browse_phase1 {
            for (hits, id, label) in [
                (&phase1.tools, "tools", "Windows Tools"),
                (&phase1.commands, "commands", "Commands"),
                (&phase1.settings, "settings", "Settings"),
            ] {
                ranked.push(Place::of(hits.best), Section::new(id, label, hits.rows.clone()));
            }
        }
        if !file_path_browse {
            let whole_name = file_items.first().is_some_and(|item| is_whole_file_name(&text, &item.title));
            let place = if whole_name { Place::WholeFileName } else { Place::Files };
            ranked.push(place, Section::new("files", "Files & Folders", file_items));
        }
        if !power_plan_picker {
            ranked.push(Place::Last, Section::new("power-plans", "Power plans", power_plan_items));
        }
        out = ranked.in_order();

        let indexing_or_busy = files_busy || file_indexing.unwrap_or(false) || *file_index_ready == Some(false);
        if out.is_empty() && !indexing_or_busy && !files_error && !file_path_browse {
            out.push(Section::new("fallback", "No Local Matches", vec![Rc::new(copy_item(normalized))]));
        }
    }

    let sections = if normalized.is_empty() { order_sections(out, *section_order) } else { out };
    let flat_items = sections
        .iter()
        .flat_map(|section| {
            section.groups.iter().flatten().flat_map(|group| group.items.iter()).chain(section.items.iter())
        })
        .cloned()
        .collect();
    BuiltSections { sections, flat_items }
}

/// Where a section goes in the list of a typed query. Enter runs the first row,
/// so the section with the best match goes first. Sections of one place keep the
/// order in which they are added: a few points of score never move a section.
///
/// The files arrive after the other sections, when the user may already press
/// Enter. So they stay below every section that names what was typed, and pass
/// only weak matches, and only with a file of exactly that name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Last,
    Files,
    Guess,
    Weak,
    WholeFileName,
    Word,
    Start,
    Whole,
    Top,
}

impl Place {
    fn of(score: i32) -> Self {
        match MatchClass::of(score) {
            MatchClass::Guess => Self::Guess,
            MatchClass::Weak => Self::Weak,
            MatchClass::Word => Self::Word,
            MatchClass::Start => Self::Start,
            MatchClass::Whole => Self::Whole,
        }
    }
}

#[derive(Default)]
struct RankedSections(Vec<(Place, Section)>);

impl RankedSections {
    /// Adds a section, unless it has no rows.
    fn push(&mut self, place: Place, section: Section) {
        let has_groups = section.groups.as_ref().is_some_and(|groups| !groups.is_empty());
        if !section.items.is_empty() || has_groups {
            self.0.push((place, section));
        }
    }

    fn in_order(mut self) -> Vec<Section> {
        self.0.sort_by_key(|(place, _)| std::cmp::Reverse(*place));
        self.0.into_iter().map(|(_, section)| section).collect()
    }
}

/// Equal once both are lowercase, as `to_lowercase` writes them.
fn same_without_case(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() { a.eq_ignore_ascii_case(b) } else { a.to_lowercase() == b.to_lowercase() }
}

pub(crate) fn best_score<'a>(hits: impl IntoIterator<Item = &'a Phase1Hit>) -> i32 {
    hits.into_iter().map(|hit| hit.score).max().unwrap_or(0)
}

/// The query is the file's name, with or without its extension.
fn is_whole_file_name(query: &Query, name: &str) -> bool {
    let whole = |text: &str| query.score(text) == Some(EXACT);
    whole(name) || name.rsplit_once('.').is_some_and(|(stem, _)| whole(stem))
}

fn order_sections(sections: Vec<Section>, requested_order: Option<&[String]>) -> Vec<Section> {
    let Some(requested_order) = requested_order.filter(|order| !order.is_empty()) else {
        return sections;
    };
    let mut remaining: Vec<Option<Section>> = sections.into_iter().map(Some).collect();
    let mut ordered = Vec::new();
    for id in requested_order {
        if let Some(slot) = remaining.iter_mut().find(|slot| slot.as_ref().is_some_and(|s| s.id == *id)) {
            ordered.extend(slot.take());
        }
    }
    ordered.extend(remaining.into_iter().flatten());
    ordered
}

fn build_apps_section(rows: &[&Rc<PaletteItem>], groups: &[AppGroup], limit: usize) -> Option<Section> {
    if rows.is_empty() {
        return None;
    }
    let id_of = |row: &Rc<PaletteItem>| -> Option<Arc<str>> { row.app_id().cloned().map(Arc::from) };
    // Most people have no groups.
    let row_by_id: HashMap<Arc<str>, &Rc<PaletteItem>> = match groups.is_empty() {
        true => HashMap::new(),
        false => rows.iter().filter_map(|row| Some((id_of(row)?, *row))).collect(),
    };
    let mut grouped_ids: HashSet<Arc<str>> = HashSet::new();
    let mut group_sections: Vec<AppGroupSection> = Vec::new();

    for group in groups {
        let items: Vec<Rc<PaletteItem>> = group
            .app_ids
            .iter()
            .filter(|app_id| !grouped_ids.contains(app_id.as_str()))
            .filter_map(|app_id| row_by_id.get(app_id.as_str()))
            .take(limit)
            .map(|row| Rc::clone(row))
            .collect();
        if items.is_empty() {
            continue;
        }
        grouped_ids.extend(items.iter().filter_map(&id_of).filter(|id| !id.is_empty()));
        group_sections.push(AppGroupSection {
            group_id: group.id.clone().into(),
            id: format!("apps-group-{}", group.id).into(),
            label: group.name.clone().into(),
            items: if group.collapsed { Vec::new() } else { items },
            collapsed: group.collapsed,
        });
    }

    let is_grouped = |row: &Rc<PaletteItem>| row.app_id().is_some_and(|id| grouped_ids.contains::<str>(id));
    let ungrouped: Vec<Rc<PaletteItem>> =
        rows.iter().filter(|row| !is_grouped(row)).take(limit).map(|row| Rc::clone(row)).collect();
    if ungrouped.is_empty() && group_sections.is_empty() {
        return None;
    }
    Some(Section { groups: Some(group_sections), ..Section::new("apps", "Apps", ungrouped) })
}

/// Runs the selected result (clipboard-style ids must not hide the window).
pub fn is_clipboard_kind(id: &str) -> bool {
    id.starts_with("calc::") || id.starts_with("copy::")
}

pub fn app_palette_item(app: &AppEntry) -> PaletteItem {
    // An empty location is kept (not nullish).
    let local_target: Option<&str> = app.location.as_deref().or_else(|| {
        truthy(app.path.as_deref()).filter(|path| path.contains(':') || path.starts_with("\\\\"))
    });
    let title = SharedString::from(app.name.clone());
    PaletteItem {
        elevatable: is_elevatable_path(app.path.as_deref()),
        shell_path: local_target.map(|path| path.to_owned().into()),
        copy_path: app_copy_path(app).map(SharedString::from),
        ..PaletteItem::new(
            format!("app::{}", app.app_id),
            title.clone(),
            PaletteIcon::App { name: title, icon: app.icon.clone() },
            RowAction::LaunchApp { id: app.app_id.clone().into() },
        )
    }
}

/// The exe (or URL) an app runs, else its shortcut, else its AUMID through
/// `shell:AppsFolder` (Windows apps such as File Explorer have no file).
fn app_copy_path(app: &AppEntry) -> Option<String> {
    truthy(app.path.as_deref())
        .or_else(|| truthy(app.location.as_deref()))
        .map(str::to_owned)
        .or_else(|| apps_folder_path(app.aumid.as_deref().or(Some(app.app_id.as_str()))))
}

pub fn apps_folder_path(aumid: Option<&str>) -> Option<String> {
    truthy(aumid).map(|aumid| format!("shell:AppsFolder\\{aumid}"))
}

fn calc_item(value: f64) -> PaletteItem {
    let formatted = SharedString::from(format_number(value));
    PaletteItem {
        subtitle: Some("Copy result to clipboard".into()),
        history_title: Some(format!("Calculate {formatted}").into()),
        toast_detail: Some(formatted.clone()),
        ..PaletteItem::new(
            format!("calc::{formatted}"),
            formatted.clone(),
            PaletteIcon::Tile { icon: LucideIcon("Calculator"), tint: "iris" },
            RowAction::Clipboard(formatted),
        )
    }
}

fn copy_item(query: &str) -> PaletteItem {
    let query = SharedString::from(query.to_owned());
    PaletteItem {
        subtitle: Some("No files, folders, or apps matched".into()),
        history_title: Some(query.clone()),
        ..PaletteItem::new(
            format!("copy::{query}"),
            format!("Copy \u{201C}{query}\u{201D}"),
            PaletteIcon::Tile { icon: LucideIcon("ClipboardCopy"), tint: "slate" },
            RowAction::Clipboard(query),
        )
    }
}

pub fn quick_access_palette_item(entry: &QuickAccessEntry) -> PaletteItem {
    // Kinds are sanitized against QUICK_ACCESS_KINDS before they get here.
    let (icon, tint): (&str, TileTint) = match entry.kind.as_str() {
        "home" => ("House", "iris"),
        "desktop" => ("Monitor", "azure"),
        "downloads" => ("Download", "mint"),
        "documents" => ("FileText", "slate"),
        "pictures" => ("Images", "amber"),
        "music" => ("Music", "rose"),
        "videos" => ("FileVideo", "rose"),
        // TODO(port): the source renders no icon for an unknown kind; the provider never passes one.
        _ => ("Folder", "slate"),
    };
    let path = SharedString::from(entry.path.clone());
    // Short names people type; the path is no keyword, its folders ("Users")
    // are in every item.
    let short = match entry.kind.as_str() {
        "documents" => "docs",
        "pictures" => "pics",
        _ => "",
    };
    let keywords = ["open", "folder", "files", entry.kind.as_str(), short];
    PaletteItem {
        subtitle: Some(path.clone()),
        keywords: keywords.into_iter().filter(|word| !word.is_empty()).map(str::to_owned).collect(),
        shell_path: Some(path.clone()),
        copy_path: Some(path.clone()),
        is_directory: true,
        quick_access_kind: Some(entry.kind.clone().into()),
        ..PaletteItem::new(
            path_item_id(&path, true),
            entry.name.clone(),
            PaletteIcon::Tile { icon: LucideIcon(icon), tint },
            RowAction::OpenPath { path },
        )
    }
}

/// The row of a file result. The list adds the cached preview (`with_preview`).
pub fn file_row(entry: &FileEntry) -> PaletteItem {
    let (icon, tint) = file_appearance(entry);
    let path = SharedString::from(entry.path.clone());
    let title = SharedString::from(entry.name.clone());
    let icon = match truthy(entry.thumbnail.as_deref()) {
        Some(src) => PaletteIcon::Image { src: src.into(), name: title.clone() },
        None => PaletteIcon::Tile { icon: LucideIcon(icon), tint },
    };
    PaletteItem {
        subtitle: Some(entry.parent.clone().into()),
        shell_path: Some(path.clone()),
        copy_path: Some(path.clone()),
        is_directory: entry.is_directory,
        elevatable: !entry.is_directory && is_elevatable_path(Some(&path)),
        ..PaletteItem::new(path_item_id(&path, entry.is_directory), title, icon, RowAction::OpenPath { path })
    }
}

/// The row with the cached preview of its file, when there is one.
fn with_preview(row: &Rc<PaletteItem>, preview: &dyn Fn(&str) -> Option<Arc<str>>) -> Rc<PaletteItem> {
    let path = row.path().filter(|_| row.is_picture());
    match path.and_then(preview).filter(|src| !src.is_empty()) {
        Some(src) => {
            let icon = PaletteIcon::Image { src, name: row.title.clone() };
            if icon == row.icon { Rc::clone(row) } else { Rc::new(PaletteItem { icon, ..PaletteItem::clone(row) }) }
        }
        None => Rc::clone(row),
    }
}

const IMAGE_EXTENSIONS: [&str; 20] = [
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "svg", "ico", "tiff", "tif", "avif", "heic", "psd", "ai", "xd", "fig",
    "sketch", "raw", "cr2", "nef",
];
const VIDEO_EXTENSIONS: [&str; 10] = ["mp4", "mov", "mkv", "avi", "webm", "wmv", "flv", "m4v", "3gp", "ts"];
const AUDIO_EXTENSIONS: [&str; 11] = ["mp3", "wav", "flac", "m4a", "aac", "ogg", "wma", "opus", "aiff", "mid", "midi"];
const ARCHIVE_EXTENSIONS: [&str; 10] = ["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso", "cab", "tgz"];
const TEXT_EXTENSIONS: [&str; 38] = [
    "txt", "md", "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "csv", "rtf", "odt", "ods", "odp", "json", "xml",
    "yaml", "yml", "toml", "html", "css", "js", "ts", "tsx", "jsx", "rs", "py", "c", "cpp", "h", "cs", "java", "go",
    "sql", "sh", "bat", "cmd", "ps1",
];

fn file_appearance(entry: &FileEntry) -> (&'static str, TileTint) {
    if entry.is_directory {
        return ("Folder", "azure");
    }
    // `name.split(".").pop()`: the text after the last dot, or the whole name.
    let extension = entry.name.rsplit('.').next().unwrap_or("");
    if IMAGE_EXTENSIONS.iter().any(|ext| extension.eq_ignore_ascii_case(ext)) {
        ("FileImage", "amber")
    } else if VIDEO_EXTENSIONS.iter().any(|ext| extension.eq_ignore_ascii_case(ext)) {
        ("FileVideo", "rose")
    } else if AUDIO_EXTENSIONS.iter().any(|ext| extension.eq_ignore_ascii_case(ext)) {
        ("Music", "mint")
    } else if ARCHIVE_EXTENSIONS.iter().any(|ext| extension.eq_ignore_ascii_case(ext)) {
        ("FileArchive", "amber")
    } else if TEXT_EXTENSIONS.iter().any(|ext| extension.eq_ignore_ascii_case(ext)) {
        ("FileText", "slate")
    } else {
        ("File", "slate")
    }
}

fn path_item_id(path: &str, is_directory: bool) -> String {
    format!("file::{}::{path}", if is_directory { "d" } else { "f" })
}

const DIRECTORY_PREFIX: &str = "file::d::";
const FILE_PREFIX: &str = "file::f::";

/// Parses the persisted item id back into a filesystem path, when it is one.
pub fn history_file_path(id: &str) -> Option<&str> {
    id.strip_prefix(DIRECTORY_PREFIX).or_else(|| id.strip_prefix(FILE_PREFIX))
}

fn rehydrate(
    history: &HistoryEntry,
    apps: &PaletteApps,
    existing_history_paths: &HashSet<String>,
    file_thumbnail: &dyn Fn(&str) -> Option<Arc<str>>,
) -> Option<Rc<PaletteItem>> {
    if let Some(app_id) = history.id.strip_prefix("app::") {
        return apps.row(app_id).cloned();
    }
    let is_directory = history.id.starts_with(DIRECTORY_PREFIX);
    let path = history.id.strip_prefix(if is_directory { DIRECTORY_PREFIX } else { FILE_PREFIX })?;
    if !existing_history_paths.contains(path) {
        return None;
    }
    // `Math.max(lastIndexOf("\\"), lastIndexOf("/")) > 0`; both separators are ASCII,
    // so the byte index is > 0 exactly when the UTF-16 index is.
    let boundary = path.rfind(['\\', '/']).filter(|b| *b > 0);
    let row = file_row(&FileEntry {
        name: history.title.clone(),
        path: path.to_owned(),
        parent: boundary.map_or(path, |b| &path[..b]).to_owned(),
        is_directory,
        thumbnail: None,
    });
    Some(with_preview(&Rc::new(row), file_thumbnail))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lib::types::Phase1Response;
    use prism_core::query::Phase1Kind;

    fn hit(kind: Phase1Kind, title: &str, score: i32) -> Phase1Hit {
        let uri = (kind == Phase1Kind::Action).then(|| format!("ms-settings:{title}"));
        let app_id = (kind == Phase1Kind::App).then(|| title.to_owned());
        Phase1Hit { id: format!("{}::{title}", kind.as_str()), kind, title: title.into(), score, app_id, uri, ..Default::default() }
    }

    fn quick(kind: &str, name: &str) -> Rc<PaletteItem> {
        let path = format!("C:\\Users\\demo\\{name}");
        Rc::new(quick_access_palette_item(&QuickAccessEntry { name: name.into(), path, kind: kind.into() }))
    }

    /// The rows of a typed query as "section: title".
    fn rows(query: &str, phase1: &Phase1Response, files: &[&str]) -> Vec<String> {
        let files: Vec<Rc<PaletteItem>> = files
            .iter()
            .map(|name| FileEntry { name: (*name).into(), path: format!("C:\\work\\{name}"), ..Default::default() })
            .map(|entry| Rc::new(file_row(&entry)))
            .collect();
        let built = build_sections(&PaletteSources {
            query,
            apps: &PaletteApps::default(),
            quick_items: &[quick("desktop", "Desktop"), quick("documents", "Documents"), quick("pictures", "Pictures")],
            quick_access_collapsed: false,
            app_groups: &[],
            section_order: None,
            pinned_app_ids: &[],
            history: &[],
            existing_history_paths: &HashSet::new(),
            file_thumbnail: &|_| None,
            file_rows: &files,
            file_result_query: query,
            file_path_browse: false,
            files_busy: files.is_empty(),
            files_error: false,
            file_indexing: Some(false),
            file_index_ready: Some(true),
            phase1: Some(&Phase1Rows::new(phase1.clone())),
            power_plans: &[],
        });
        built.sections.iter().flat_map(|s| s.items.iter().map(move |item| format!("{}: {}", s.id, item.title))).collect()
    }

    fn reply(query: &str, apps: &[(&str, i32)], settings: &[(&str, i32)]) -> Phase1Response {
        let hits = |kind, entries: &[(&str, i32)]| entries.iter().map(|(title, score)| hit(kind, title, *score)).collect();
        Phase1Response {
            query: query.into(),
            apps: hits(Phase1Kind::App, apps),
            actions: hits(Phase1Kind::Action, settings),
            ..Default::default()
        }
    }

    #[test]
    fn enter_runs_the_command_prompt_for_cmd() {
        // Quick Access listed Desktop, Downloads, and Documents first: their
        // paths have the letters c, m, d.
        assert_eq!(rows("cmd", &reply("cmd", &[("Command Prompt", 899)], &[]), &[]), ["apps: Command Prompt"]);
    }

    #[test]
    fn the_section_with_the_best_match_goes_first() {
        let phase1 = reply("bluetooth", &[("Bluetooth File Transfer", 960)], &[("Bluetooth", 1_000)]);
        assert_eq!(rows("bluetooth", &phase1, &[]), ["settings: Bluetooth", "apps: Bluetooth File Transfer"]);
        // The same class of match keeps the usual order, whatever the points.
        let phase1 = reply("disk", &[("Disk Cleanup", 920)], &[("Disks & volumes", 960)]);
        assert_eq!(rows("disk", &phase1, &[]), ["apps: Disk Cleanup", "settings: Disks & volumes"]);
        assert_eq!(rows("desk", &reply("desk", &[("Desktop Goose", 920)], &[]), &[])[0], "quick: Desktop");
    }

    #[test]
    fn files_do_not_move_the_first_row_of_a_real_match() {
        for (score, title) in [(1_000, "Notepad"), (920, "Notepad++"), (880, "Classic Notepad"), (899, "Editor")] {
            let phase1 = reply("notepad", &[(title, score)], &[]);
            assert_eq!(rows("notepad", &phase1, &["notepad", "notepad.exe"])[0], format!("apps: {title}"));
        }
    }

    #[test]
    fn a_file_of_exactly_that_name_passes_weak_matches() {
        let weak = reply("hosts", &[], &[("Mobile hotspot settings", 490)]);
        assert_eq!(rows("hosts", &weak, &["hosts"]), ["files: hosts", "settings: Mobile hotspot settings"]);
        assert_eq!(rows("hosts", &weak, &["hosts.txt"])[0], "files: hosts.txt");
        assert_eq!(rows("hosts", &weak, &["hosts-old"])[0], "settings: Mobile hotspot settings");
    }

    #[test]
    fn a_reply_without_apps_lists_no_guesses() {
        let app = AppEntry { name: "Event Viewer".into(), app_id: "eventvwr".into(), ..Default::default() };
        assert_eq!(rows("env", &reply("env", &[], &[("Environment", 920)]), &[]), ["settings: Environment"]);
        // While the reply is on the way, the palette searches its own list.
        assert_eq!(search_apps(&[app], &Query::new("event"), 6).len(), 1);
    }

    #[test]
    fn short_names_find_quick_access_folders() {
        assert_eq!(rows("docs", &reply("docs", &[], &[]), &[]), ["quick: Documents"]);
        assert_eq!(rows("pics", &reply("pics", &[], &[]), &[]), ["quick: Pictures"]);
    }
}
