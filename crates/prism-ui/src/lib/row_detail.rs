//! The text at the right end of a result row, and the verb the footer shows
//! for Enter.

use crate::lib::types::{PaletteItem, RowAction};

/// A path that does not fit loses its middle folders. The drive and the last
/// folders stay: they tell two results with the same name apart.
pub fn fit_path(path: &str, mut fits: impl FnMut(&str) -> bool) -> String {
    if fits(path) {
        return path.to_owned();
    }
    let separator = if path.contains('\\') { '\\' } else { '/' };
    let unc = if path.starts_with("\\\\") { "\\\\" } else { "" };
    let parts: Vec<&str> = path.split(separator).filter(|part| !part.is_empty()).collect();
    for from in 2..parts.len() {
        let tail = parts[from..].join(&separator.to_string());
        let short = format!("{unc}{}{separator}\u{2026}{separator}{tail}", parts[0]);
        if fits(&short) {
            return short;
        }
    }
    match parts.last() {
        Some(last) if parts.len() > 1 => format!("\u{2026}{separator}{last}"),
        _ => path.to_owned(),
    }
}

pub fn is_path(text: &str) -> bool {
    text.contains('\\') || text.contains('/')
}

/// What a row says beside its title. The section header names the kind of the
/// rows, so a detail that only repeats it is left out.
pub fn row_detail(item: &PaletteItem) -> Option<&str> {
    let subtitle: &str = item.subtitle.as_ref()?;
    let detail = if item.id.starts_with("window::") {
        subtitle.strip_prefix("Open window").map_or(subtitle, |rest| rest.trim_start_matches(" \u{00B7} "))
    } else if item.id.starts_with("power-plan::") {
        subtitle.strip_prefix("Power plan").map_or(subtitle, |rest| rest.trim_start_matches(" \u{00B7} "))
    } else if item.id.starts_with("action::") {
        let rest = ["Windows Settings", "Windows Tools"].iter().find_map(|kind| subtitle.strip_prefix(kind));
        rest.map_or(subtitle, |rest| rest.trim_start_matches(" \u{00B7} "))
    } else if item.id.starts_with("calc::") || item.id.starts_with("copy::") {
        ""
    } else {
        subtitle
    };
    (!detail.is_empty()).then_some(detail)
}

/// What Enter does with `item`.
pub fn enter_verb(item: &PaletteItem) -> &'static str {
    match &item.run {
        RowAction::Clipboard(_) => "copy",
        RowAction::FocusWindow { .. } => "switch",
        RowAction::SetPowerPlan { .. } => "activate",
        RowAction::ExecuteAction { .. } if item.copy_path.is_none() => "run",
        _ => "open",
    }
}

/// An action that ends the session, with the words for its second press.
pub fn confirm_prompt(id: &str) -> Option<&'static str> {
    match id {
        "action::power.restart" => Some("Press again to restart"),
        "action::power.shutdown" => Some("Press again to shut down"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lib::types::{LucideIcon, PaletteIcon};

    fn item(id: &str, subtitle: Option<&str>, run: RowAction) -> PaletteItem {
        let icon = PaletteIcon::Tile { icon: LucideIcon("File"), tint: "slate" };
        let mut item = PaletteItem::new(id.to_owned(), "Title", icon, run);
        item.subtitle = subtitle.map(|text| text.to_owned().into());
        item
    }

    fn within(max: usize) -> impl Fn(&str) -> bool {
        move |text| text.chars().count() <= max
    }

    #[test]
    fn a_path_that_fits_stays() {
        assert_eq!(fit_path("C:\\Users\\demo", within(20)), "C:\\Users\\demo");
    }

    #[test]
    fn a_long_path_keeps_the_drive_and_as_many_last_folders_as_fit() {
        let path = "C:\\Users\\demo\\Videos\\Trips\\2026";
        assert_eq!(fit_path(path, within(28)), "C:\\\u{2026}\\demo\\Videos\\Trips\\2026");
        assert_eq!(fit_path(path, within(20)), "C:\\\u{2026}\\Trips\\2026");
        assert_eq!(fit_path(path, within(10)), "C:\\\u{2026}\\2026");
    }

    #[test]
    fn the_last_folder_stays_when_nothing_fits() {
        assert_eq!(fit_path("C:\\Users\\a very long folder name", within(5)), "\u{2026}\\a very long folder name");
        assert_eq!(fit_path("one-long-name", within(3)), "one-long-name");
    }

    #[test]
    fn a_network_path_keeps_its_server() {
        assert_eq!(fit_path("\\\\nas\\media\\films\\2026", within(14)), "\\\\nas\\\u{2026}\\2026");
    }

    #[test]
    fn a_detail_that_repeats_the_section_is_left_out() {
        let detail = |id: &str, subtitle: &str| {
            row_detail(&item(id, Some(subtitle), RowAction::None)).map(str::to_owned)
        };
        assert_eq!(detail("window::1", "Open window \u{00B7} Code").as_deref(), Some("Code"));
        assert_eq!(detail("window::1", "Open window"), None);
        assert_eq!(detail("action::settings.display", "Windows Settings"), None);
        assert_eq!(
            detail("action::settings.display", "Windows Settings \u{00B7} from your wording").as_deref(),
            Some("from your wording")
        );
        assert_eq!(detail("action::windows.x", "Control Panel").as_deref(), Some("Control Panel"));
        assert_eq!(detail("power-plan::1", "Power plan \u{00B7} Active now").as_deref(), Some("Active now"));
        assert_eq!(detail("power-plan::1", "Power plan"), None);
        assert_eq!(detail("calc::96", "Copy result to clipboard"), None);
        assert_eq!(detail("file::f::C:\\a.txt", "C:\\").as_deref(), Some("C:\\"));
    }

    #[test]
    fn the_enter_verb_names_what_the_row_does() {
        assert_eq!(enter_verb(&item("calc::96", None, RowAction::Clipboard("96".into()))), "copy");
        assert_eq!(enter_verb(&item("window::1", None, RowAction::FocusWindow { hwnd: 1 })), "switch");
        assert_eq!(enter_verb(&item("power-plan::1", None, RowAction::SetPowerPlan { guid: "1".into() })), "activate");
        let mut page = item("action::settings.display", None, RowAction::ExecuteAction { id: "settings.display".into() });
        assert_eq!(enter_verb(&page), "run");
        page.copy_path = Some("ms-settings:display".into());
        assert_eq!(enter_verb(&page), "open");
    }

    #[test]
    fn only_actions_that_end_the_session_ask_twice() {
        assert!(confirm_prompt("action::power.restart").is_some());
        assert!(confirm_prompt("action::power.shutdown").is_some());
        assert!(confirm_prompt("action::power.lock").is_none());
        assert!(confirm_prompt("action::power.sleep").is_none());
        assert!(confirm_prompt("app::c:\\restart.exe").is_none());
    }
}
