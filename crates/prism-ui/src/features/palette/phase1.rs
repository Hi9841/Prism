//! Palette items built from backend Phase 1 hits.

use std::rc::Rc;
use std::sync::Arc;

use gpui::SharedString;
use prism_vocab::ActionSection;

use crate::lib::types::{
    LucideIcon, PaletteIcon, PaletteItem, Phase1Hit, Phase1Response, PowerPlanHit, RowAction, TileTint,
    is_elevatable_path,
};

/// A Phase 1 reply as rows. They are made once: the file results arrive later,
/// and the list is then built again with the same rows.
pub struct Phase1Rows {
    /// The query that the reply answers, lowercase.
    query: String,
    pub windows: Hits,
    /// The app hits. Their rows are the ones of the palette's own list.
    pub apps: Vec<Phase1Hit>,
    pub tools: Hits,
    pub commands: Hits,
    pub settings: Hits,
}

/// The rows of one section, and the best score of them.
#[derive(Default)]
pub struct Hits {
    pub rows: Vec<Rc<PaletteItem>>,
    pub best: i32,
}

impl Hits {
    fn push(&mut self, hit: &Phase1Hit, row: PaletteItem) {
        self.rows.push(Rc::new(row));
        self.best = self.best.max(hit.score);
    }
}

impl Phase1Rows {
    pub fn new(reply: Phase1Response) -> Self {
        let mut windows = Hits::default();
        reply.windows.iter().for_each(|hit| windows.push(hit, window_palette_item(hit)));
        let (mut tools, mut commands, mut settings) = (Hits::default(), Hits::default(), Hits::default());
        for hit in &reply.actions {
            let section = match ActionSection::of(hit.kind.as_str(), hit.source.as_deref(), hit.uri.as_deref()) {
                ActionSection::WindowsTools => &mut tools,
                ActionSection::Commands => &mut commands,
                ActionSection::Settings => &mut settings,
            };
            section.push(hit, action_palette_item(hit));
        }
        Self { query: reply.query.trim().to_lowercase(), windows, apps: reply.apps, tools, commands, settings }
    }

    pub fn answers(&self, query: &str) -> bool {
        self.query == query.trim().to_lowercase()
    }
}

fn non_empty(text: &str) -> Option<SharedString> {
    (!text.is_empty()).then(|| text.to_owned().into())
}

fn icon_for_key(key: &str) -> Option<(LucideIcon, TileTint)> {
    Some(match key {
        "nightlight" => (LucideIcon("Moon"), "amber"),
        "display" => (LucideIcon("Monitor"), "azure"),
        "hdr" => (LucideIcon("Sun"), "amber"),
        "bluetooth" => (LucideIcon("Bluetooth"), "azure"),
        "sound" => (LucideIcon("Volume2"), "mint"),
        "storage" => (LucideIcon("HardDrive"), "slate"),
        "power" => (LucideIcon("Power"), "rose"),
        "update" => (LucideIcon("RefreshCw"), "azure"),
        "network" => (LucideIcon("Wifi"), "azure"),
        "mute" => (LucideIcon("VolumeX"), "rose"),
        "unmute" => (LucideIcon("Volume2"), "mint"),
        "lock" => (LucideIcon("Lock"), "slate"),
        "sleep" => (LucideIcon("Moon"), "iris"),
        "shutdown" => (LucideIcon("Power"), "rose"),
        "restart" => (LucideIcon("RotateCcw"), "amber"),
        "window" => (LucideIcon("AppWindow"), "azure"),
        "settings" => (LucideIcon("House"), "azure"),
        "control-panel" => (LucideIcon("Settings2"), "azure"),
        "device" => (LucideIcon("Cpu"), "azure"),
        "performance" => (LucideIcon("Wrench"), "amber"),
        "power-plan" => (LucideIcon("BatteryCharging"), "mint"),
        "tool" => (LucideIcon("Wrench"), "slate"),
        _ => return None,
    })
}

fn action_palette_item(hit: &Phase1Hit) -> PaletteItem {
    let (icon, tint) = icon_for_key(hit.icon_key.as_deref().unwrap_or("settings"))
        .unwrap_or((LucideIcon("House"), "azure"));
    let action_id = match &hit.action_id {
        Some(id) => id.clone(),
        None => hit.id.strip_prefix("action::").unwrap_or(&hit.id).to_owned(),
    };
    let title = SharedString::from(hit.title.clone());
    let icon = match hit.icon.as_deref().filter(|icon| !icon.is_empty()) {
        Some(icon) => PaletteIcon::App { name: title.clone(), icon: Some(icon.into()) },
        None => PaletteIcon::Tile { icon, tint },
    };
    PaletteItem {
        subtitle: non_empty(&hit.subtitle),
        copy_path: hit.uri.as_deref().and_then(non_empty),
        ..PaletteItem::new(hit.id.clone(), title, icon, RowAction::ExecuteAction { id: action_id.into() })
    }
}

pub fn power_plan_palette_item(hit: &PowerPlanHit) -> PaletteItem {
    PaletteItem {
        subtitle: Some(if hit.active { "Power plan · Active now" } else { "Power plan" }.into()),
        ..PaletteItem::new(
            format!("power-plan::{}", hit.guid),
            hit.name.clone(),
            PaletteIcon::Tile { icon: LucideIcon("Power"), tint: if hit.active { "mint" } else { "slate" } },
            RowAction::SetPowerPlan { guid: hit.guid.clone().into() },
        )
    }
}

fn window_palette_item(hit: &Phase1Hit) -> PaletteItem {
    let (icon, tint) = icon_for_key("window").expect("window icon");
    let run = match hit.hwnd {
        None => RowAction::None,
        Some(hwnd) => RowAction::FocusWindow { hwnd },
    };
    PaletteItem {
        subtitle: non_empty(&hit.subtitle),
        ..PaletteItem::new(hit.id.clone(), hit.title.clone(), PaletteIcon::Tile { icon, tint }, run)
    }
}

/// The row of an app that Phase 1 knows and the palette's list does not have yet.
pub fn app_hit_palette_item(hit: &Phase1Hit) -> Option<PaletteItem> {
    let app_id = hit.app_id.as_deref().filter(|id| !id.is_empty())?;
    let title = SharedString::from(hit.title.clone());
    let icon = hit.icon.as_deref().filter(|icon| !icon.is_empty()).map(Arc::from);
    let copy_path = hit
        .path
        .clone()
        .filter(|path| !path.is_empty())
        .or_else(|| crate::features::palette::sections::apps_folder_path(Some(app_id)));
    Some(PaletteItem {
        subtitle: non_empty(&hit.subtitle),
        elevatable: is_elevatable_path(hit.path.as_deref()),
        copy_path: copy_path.map(SharedString::from),
        ..PaletteItem::new(
            hit.id.clone(),
            title.clone(),
            PaletteIcon::App { name: title, icon },
            RowAction::LaunchApp { id: app_id.to_owned().into() },
        )
    })
}
