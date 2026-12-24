//! Shared UI data shapes and pure helpers.

use std::sync::Arc;

use gpui::SharedString;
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteIcon {
    Tile { icon: LucideIcon, tint: TileTint },
    Emoji { char: String },
    /// `src` is a data URL shared across cache and rebuilt rows without copying.
    Image { src: Arc<str>, name: SharedString },
    /// `icon` is a data URL shared across list rebuilds without copying.
    App { name: SharedString, icon: Option<Arc<str>> },
}

/// Typed action attached to a palette row or context menu entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowAction {
    None,
    LaunchApp { id: SharedString },
    LaunchAppAsAdmin { id: SharedString },
    OpenPath { path: SharedString },
    OpenPathLocation { path: SharedString },
    RunPathAsAdmin { path: SharedString },
    ShowPathProperties { path: SharedString },
    /// Reads the live taskbar pin state at click time, then flips it.
    TogglePin { path: SharedString },
    ExecuteAction { id: SharedString },
    SetPowerPlan { guid: SharedString },
    FocusWindow { hwnd: i64 },
    /// Writes text to the clipboard; the palette stays open.
    Clipboard(SharedString),
}

/// One row. The lists hold it as an `Rc`: a rebuild, a frame, and a listener
/// share it. Its texts are shared too, so the actions of its menu are made
/// when they are asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteItem {
    /// Stable unique id, e.g. "app::{appId}" or "file::d::{path}".
    pub id: SharedString,
    pub title: SharedString,
    pub subtitle: Option<SharedString>,
    /// The search keywords of a Quick Access row.
    pub keywords: Vec<String>,
    pub icon: PaletteIcon,
    pub run: RowAction,
    /// The file or folder of the row: a file, an app's shortcut or program.
    pub shell_path: Option<SharedString>,
    pub is_directory: bool,
    /// The row runs a program or a script that can run as administrator.
    pub elevatable: bool,
    /// What "Copy as path" copies (quoted, as Explorer does): a file or
    /// folder path, an app's exe or shortcut, `shell:AppsFolder\{AUMID}`, or
    /// a settings URI.
    pub copy_path: Option<SharedString>,
    /// Display title used when persisting to history, when it is not `title`.
    pub history_title: Option<SharedString>,
    /// Extra line shown in the toast after a clipboard-style run.
    pub toast_detail: Option<SharedString>,
    pub quick_access_kind: Option<SharedString>,
}

impl PaletteItem {
    /// An item with every optional field empty.
    pub fn new(id: impl Into<SharedString>, title: impl Into<SharedString>, icon: PaletteIcon, run: RowAction) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            subtitle: None,
            keywords: Vec::new(),
            icon,
            run,
            shell_path: None,
            is_directory: false,
            elevatable: false,
            copy_path: None,
            history_title: None,
            toast_detail: None,
            quick_access_kind: None,
        }
    }

    pub fn app_id(&self) -> Option<&SharedString> {
        match &self.run {
            RowAction::LaunchApp { id } => Some(id),
            _ => None,
        }
    }

    pub fn is_power_plan(&self) -> bool {
        matches!(self.run, RowAction::SetPowerPlan { .. })
    }

    pub fn path(&self) -> Option<&str> {
        self.shell_path.as_ref().map(AsRef::as_ref)
    }

    /// `shell_path` when it names something. Such a row can be dragged out as
    /// a Windows shell file.
    pub fn shell_target(&self) -> Option<&SharedString> {
        self.shell_path.as_ref().filter(|path| !path.is_empty())
    }

    /// A file whose content is its preview.
    pub fn is_picture(&self) -> bool {
        matches!(self.run, RowAction::OpenPath { .. })
            && !self.is_directory
            && is_picture_path(self.path())
    }

    pub fn run_as_admin(&self) -> Option<RowAction> {
        match &self.run {
            RowAction::LaunchApp { id } if self.elevatable => Some(RowAction::LaunchAppAsAdmin { id: id.clone() }),
            RowAction::OpenPath { path } if self.elevatable => Some(RowAction::RunPathAsAdmin { path: path.clone() }),
            _ => None,
        }
    }

    pub fn open_location(&self) -> Option<RowAction> {
        self.shell_target().map(|path| RowAction::OpenPathLocation { path: path.clone() })
    }

    /// The context menu labels itself from the live pin state, so the toggle
    /// re-checks at click time (`RowAction::TogglePin`).
    pub fn toggle_taskbar_pin(&self) -> Option<RowAction> {
        let can_pin = |path: &&SharedString| !self.is_directory && is_taskbar_pinable_path(Some(path));
        self.shell_target().filter(can_pin).map(|path| RowAction::TogglePin { path: path.clone() })
    }

    pub fn show_properties(&self) -> Option<RowAction> {
        self.shell_target().map(|path| RowAction::ShowPathProperties { path: path.clone() })
    }

    pub fn history_title(&self) -> &SharedString {
        self.history_title.as_ref().unwrap_or(&self.title)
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
