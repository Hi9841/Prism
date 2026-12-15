//! Shared UI data shapes and pure helpers.

use std::sync::Arc;

pub use prism_core::apps::AppEntry;
pub use prism_core::catalog::types::{
    FileEntry, FileSearchError, FileSearchErrorKind, FileSearchResponse, QuickAccessEntry, VolumeCoverage, VolumeState,
};
pub use prism_core::power::PowerPlanHit;
pub use prism_core::query::{Phase1Hit, Phase1Kind, Phase1Response};
use prism_vocab::settings;
pub use prism_vocab::settings::{
    APP_GROUP_APP_LIMIT, APP_GROUP_LIMIT, PINNED_APP_LIMIT, QUICK_ACCESS_KINDS, QUICK_ACCESS_LIMIT,
    SECTION_IDS as DEFAULT_SECTION_ORDER, VIEW_ZOOM_LEVELS,
};
use serde::{Deserialize, Serialize};

pub type TileTint = &'static str; // "iris" | "azure" | "mint" | "amber" | "rose" | "slate"

/// A lucide icon name (PascalCase, mapped to SVG assets in `gfx.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LucideIcon(pub &'static str);

#[derive(Clone, Debug, PartialEq)]
pub enum PaletteIcon {
    Tile { icon: LucideIcon, tint: TileTint },
    Emoji { char: String },
    /// `src` is a data URL shared across cache and rebuilt rows without copying.
    Image { src: Arc<str>, name: String },
    /// `icon` is a data URL shared across list rebuilds without copying.
    App { name: String, icon: Option<Arc<str>> },
}

/// Typed action attached to a palette row or context menu entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowAction {
    None,
    LaunchApp { id: String },
    LaunchAppAsAdmin { id: String },
    OpenPath { path: String },
    OpenPathLocation { path: String },
    RunPathAsAdmin { path: String },
    ShowPathProperties { path: String },
    /// Reads the live taskbar pin state at click time, then flips it.
    TogglePin { path: String },
    ExecuteAction { id: String },
    SetPowerPlan { guid: String },
    FocusWindow { hwnd: i64 },
    /// Writes text to the clipboard; the palette stays open.
    Clipboard(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct PaletteItem {
    /// Stable unique id, e.g. "app::{appId}" or "file::d::{path}".
    pub id: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub keywords: Option<Vec<String>>,
    pub icon: PaletteIcon,
    pub run: RowAction,
    pub run_as_admin: Option<RowAction>,
    pub open_location: Option<RowAction>,
    pub shell_path: Option<String>,
    /// What "Copy as path" copies (quoted, as Explorer does): a file or
    /// folder path, an app's exe or shortcut, `shell:AppsFolder\{AUMID}`, or
    /// a settings URI.
    pub copy_path: Option<String>,
    pub toggle_taskbar_pin: Option<RowAction>,
    pub show_properties: Option<RowAction>,
    pub is_picture: Option<bool>,
    /// True when the row can be dragged out as a Windows shell file.
    pub draggable: bool,
    /// Display title used when persisting to history.
    pub history_title: String,
    /// Extra line shown in the toast after a clipboard-style run.
    pub toast_detail: Option<String>,
    pub app_id: Option<String>,
    pub quick_access_kind: Option<String>,
    pub power_plan_guid: Option<String>,
}

impl PaletteItem {
    /// An item with every optional field empty.
    pub fn new(id: String, title: String, icon: PaletteIcon, history_title: String, run: RowAction) -> Self {
        Self {
            id,
            title,
            subtitle: None,
            keywords: None,
            icon,
            run,
            run_as_admin: None,
            open_location: None,
            shell_path: None,
            copy_path: None,
            toggle_taskbar_pin: None,
            show_properties: None,
            is_picture: None,
            draggable: false,
            history_title,
            toast_detail: None,
            app_id: None,
            quick_access_kind: None,
            power_plan_guid: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: String,
    pub title: String,
    pub ts: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppGroup {
    pub id: String,
    pub name: String,
    pub app_ids: Vec<String>,
    pub collapsed: bool,
}

/// The first `QUICK_ACCESS_LIMIT` kinds.
pub const DEFAULT_QUICK_ACCESS: [&str; QUICK_ACCESS_LIMIT] = {
    let mut kinds = [""; QUICK_ACCESS_LIMIT];
    let mut index = 0;
    while index < QUICK_ACCESS_LIMIT {
        kinds[index] = QUICK_ACCESS_KINDS[index];
        index += 1;
    }
    kinds
};

/// Matches `/^[a-z][a-z0-9+.-]*:\/\//i`.
fn has_url_scheme(path: &str) -> bool {
    let bytes = path.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'+' | b'.' | b'-')) {
        i += 1;
    }
    path[i..].starts_with("://")
}

/// The extension slice after the last dot of the file name, when the dot is not first.
fn file_extension_raw(path: Option<&str>) -> Option<&str> {
    let path = path.filter(|p| !p.is_empty())?;
    if has_url_scheme(path) {
        return None;
    }
    let filename = path.rsplit(['\\', '/']).next().unwrap_or("");
    let boundary = filename.rfind('.')?;
    (boundary > 0).then_some(&filename[boundary + 1..])
}

const PINNABLE_EXTENSIONS: [&str; 5] = ["exe", "lnk", "bat", "cmd", "msc"];
pub const PICTURE_EXTENSIONS: [&str; 12] =
    ["jpg", "jpeg", "png", "gif", "webp", "bmp", "svg", "ico", "tiff", "tif", "avif", "heic"];

pub fn is_elevatable_path(path: Option<&str>) -> bool {
    file_extension_raw(path)
        .is_some_and(|ext| prism_vocab::ELEVATABLE_EXTENSIONS.iter().any(|cand| ext.eq_ignore_ascii_case(cand)))
}

/// Windows' taskbar-pin shell verb applies to launchable targets only.
pub fn is_taskbar_pinable_path(path: Option<&str>) -> bool {
    file_extension_raw(path).is_some_and(|ext| PINNABLE_EXTENSIONS.iter().any(|cand| ext.eq_ignore_ascii_case(cand)))
}

/// Recognizes common image and picture file extensions for drag-out and preview.
pub fn is_picture_path(path: Option<&str>) -> bool {
    file_extension_raw(path).is_some_and(|ext| PICTURE_EXTENSIONS.iter().any(|cand| ext.eq_ignore_ascii_case(cand)))
}

fn reorder_at<T: Clone>(items: &[T], source: Option<usize>, target: Option<usize>) -> Vec<T> {
    let mut reordered = items.to_vec();
    if let (Some(source), Some(target)) = (source, target)
        && source != target
    {
        let moved = reordered.remove(source);
        reordered.insert(target, moved);
    }
    reordered
}

fn index_of(items: &[String], value: &str) -> Option<usize> {
    items.iter().position(|item| item == value)
}

pub fn reorder_pinned_apps(pinned: &[String], source: &str, target: &str) -> Vec<String> {
    reorder_at(pinned, index_of(pinned, source), index_of(pinned, target))
}

pub fn reorder_quick_access(quick: &[String], source: &str, target: &str) -> Vec<String> {
    reorder_at(quick, index_of(quick, source), index_of(quick, target))
}

pub fn reorder_sections(order: &[String], source: &str, target: &str) -> Vec<String> {
    reorder_at(order, index_of(order, source), index_of(order, target))
}

pub fn reorder_app_groups(groups: &[AppGroup], source: &str, target: &str) -> Vec<AppGroup> {
    reorder_at(
        groups,
        groups.iter().position(|g| g.id == source),
        groups.iter().position(|g| g.id == target),
    )
}

/// Steps one notch through `VIEW_ZOOM_LEVELS`.
pub fn step_view_zoom(current: u32, direction: i32) -> u32 {
    let current_index = VIEW_ZOOM_LEVELS.iter().position(|z| *z == current).map_or(-1, |i| i as i64);
    let next = (current_index + i64::from(direction)).clamp(0, VIEW_ZOOM_LEVELS.len() as i64 - 1);
    VIEW_ZOOM_LEVELS[next as usize]
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub accent: String,
    /// A custom accent (`#rrggbb`) in place of the preset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_color: Option<String>,
    /// A custom launcher background (`#rrggbb`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_color: Option<String>,
    pub width: u32,
    pub view_zoom: u32,
    pub shortcut: String,
    pub always_on_top: bool,
    pub taskbar_alignment: String,
    pub taskbar_scroll_volume: bool,
    pub theme: String,
    pub quick_access: Vec<String>,
    pub quick_access_collapsed: bool,
    pub pinned_apps: Vec<String>,
    pub app_groups: Vec<AppGroup>,
    pub section_order: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            accent: settings::ACCENTS[0].into(),
            accent_color: None,
            background_color: None,
            width: settings::DEFAULT_WIDTH,
            view_zoom: settings::DEFAULT_VIEW_ZOOM,
            shortcut: settings::SHORTCUTS[0].into(),
            always_on_top: true,
            taskbar_alignment: settings::TASKBAR_ALIGNMENTS[0].into(),
            taskbar_scroll_volume: true,
            theme: settings::THEMES[0].into(),
            quick_access: DEFAULT_QUICK_ACCESS.iter().map(|s| (*s).to_owned()).collect(),
            quick_access_collapsed: false,
            pinned_apps: Vec::new(),
            app_groups: Vec::new(),
            section_order: DEFAULT_SECTION_ORDER.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}
