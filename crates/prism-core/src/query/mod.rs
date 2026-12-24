//! Two-phase palette query.
//!
//! Phase 1 is in-process: open windows, Start Menu / UWP apps,
//! and the typed action catalog (plus Jev phrase mapping).
//! Phase 2 is SQLite FTS5 file search and stays on `search_files`.

pub(crate) mod actions;
mod app_list;
mod catalog;
mod jev;
mod keys;
mod launches;
mod open_windows;
pub mod score;

use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

use crate::action_store::ActionStore;
use crate::apps::AppEntry;
use crate::icons::Icon;
use serde::{Deserialize, Serialize};
use actions::{Action, ActionIndex, ActionKind, ActionMatch, Found, Target};
use app_list::AppMatch;
use keys::QueryKey;
use score::MatchClass;

pub use app_list::AppList;
pub use jev::IntentStore;
pub use launches::LaunchStore;
pub use open_windows::{list as list_open_windows, recent as recent_open_windows};
pub use open_windows::OpenWindow;

const WINDOW_LIMIT: usize = 8;
const APP_LIMIT: usize = 6;
const ACTION_LIMIT: usize = 16;
/// Past this many rows, only titles that start with the query add rows: the
/// settings index has long titles, and a common word is in dozens of them.
const LOOSE_ACTION_LIMIT: usize = 8;
/// A bare executable that no shortcut names (`updater`, `VSLauncher`) stays
/// below every app whose title starts with the query, or whose own name does.
const EXECUTABLE_CAP: i32 = 850;
/// "Uninstall Telegram" is no answer to "telegram": it shows when nothing
/// better does, or when the query asks for it.
const UNINSTALLER_CAP: i32 = 600;
/// When an entry's title starts with the query, or has it as a word, hits
/// below this score (letters close together, inside a word, part of a keyword)
/// only fill the list.
const NOISE_BELOW_WORD: i32 = 760;
/// The score of an action that the wording asks for (`jev`).
const INTENT_SCORE: i32 = 10_000;
/// The typo pass runs when no entry scores this much.
const TYPOS_BELOW: i32 = 800;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Phase1Kind {
    Window,
    App,
    #[default]
    Action,
}

impl Phase1Kind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::App => "app",
            Self::Action => "action",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Phase1Hit {
    pub id: String,
    pub kind: Phase1Kind,
    pub title: String,
    pub subtitle: String,
    pub score: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hwnd: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<Icon>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Phase1Response {
    pub query: String,
    pub windows: Vec<Phase1Hit>,
    pub apps: Vec<Phase1Hit>,
    pub actions: Vec<Phase1Hit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intent_action_id: Option<String>,
}

pub fn empty_phase1(query: &str) -> Phase1Response {
    Phase1Response {
        query: query.to_string(),
        windows: Vec::new(),
        apps: Vec::new(),
        actions: Vec::new(),
        intent_action_id: None,
    }
}

pub fn phase1(
    query: &str,
    apps: &AppList,
    windows: &[OpenWindow],
    intent: &IntentStore,
    launches: &LaunchStore,
) -> Phase1Response {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return empty_phase1("");
    }
    let query_lower = trimmed.to_lowercase();
    let intent_action_id = jev::resolve(&query_lower, intent).map(str::to_string);

    // Prepared once: one keystroke scores it against every title and keyword
    // that its key does not rule out.
    let prepared = score::Query::new(&query_lower);
    let key = QueryKey::of(&prepared);
    let window_hits = open_windows::search(&prepared, windows, WINDOW_LIMIT)
        .into_iter()
        .map(|(window, score)| window_hit(window, score))
        .collect();
    let sources: Vec<Arc<ActionIndex>> = ACTION_SOURCES.iter().filter_map(|source| (source.entries)()).collect();
    let cap = |app: &AppEntry, score: i32| cap_app(&prepared, app, score);
    let mut app_scores = apps.search(&prepared, &key, cap);
    let mut actions = Found::default();
    sources.iter().for_each(|source| source.search(&prepared, &key, &mut actions));
    // The keywords of a setting never reach the limits that `best` is for.
    let mut best = actions.best().max(app_scores.best());
    if best < TYPOS_BELOW && intent_action_id.is_none() {
        apps.search_typos(&prepared, &key, cap, &mut app_scores);
        // A title that matches both ways shows once, with the better score.
        sources.iter().for_each(|source| source.search_typos(&prepared, &key, &mut actions));
        best = actions.best().max(app_scores.best());
    }
    let least = if best >= score::WORD_MATCH { NOISE_BELOW_WORD } else { i32::MIN };
    let app_hits = rank_apps(apps.matches(&app_scores).filter(|hit| hit.score >= least), launches);
    let actions = std::iter::from_fn(|| actions.next(&prepared)).take_while(|found| found.score() >= least);
    let actions = rank_actions(actions, &app_hits, intent_action_id.as_deref());

    Phase1Response {
        query: trimmed.to_string(),
        windows: window_hits,
        apps: app_hits,
        actions,
        intent_action_id,
    }
}

/// A source of action hits. Phase 1 search, `execute` and the backend start
/// all walk `ACTION_SOURCES`, so a new source is one entry there. The ids of
/// the sources do not overlap (`settings.*`, `windows.*` / `control-panel::*`,
/// `settings-index::*`).
pub(crate) struct ActionSource {
    /// The list that the source reads from Windows and saves.
    pub(crate) store: Option<&'static ActionStore>,
    /// The index, or `None` while it is still being read.
    entries: fn() -> Option<Arc<ActionIndex>>,
    /// Runs the source's action `id`; `None` when `id` is not the source's.
    execute: fn(&str) -> Option<Result<(), String>>,
}

/// In search order: on an equal score and title, the earlier source's hit stays.
pub(crate) const ACTION_SOURCES: [ActionSource; 3] = [
    ActionSource { store: None, entries: catalog_entries, execute: execute_catalog },
    ActionSource {
        store: Some(&crate::windows_tools::STORE),
        entries: crate::windows_tools::cached,
        execute: crate::windows_tools::execute,
    },
    ActionSource {
        store: Some(&crate::settings_index::STORE),
        entries: crate::settings_index::cached,
        execute: crate::settings_index::execute,
    },
];

pub fn execute(action_id: &str) -> Result<(), String> {
    ACTION_SOURCES
        .iter()
        .find_map(|source| (source.execute)(action_id))
        .unwrap_or_else(|| Err(format!("unknown Windows tool '{action_id}'")))
}

fn execute_catalog(action_id: &str) -> Option<Result<(), String>> {
    catalog::get(action_id).map(catalog::execute)
}

fn catalog_entries() -> Option<Arc<ActionIndex>> {
    static INDEX: LazyLock<Arc<ActionIndex>> = LazyLock::new(|| {
        let action = |action: &catalog::TypedAction| Action {
            kind: ActionKind::Curated,
            id: action.id.to_string(),
            title: action.title.to_string(),
            subtitle: action.subtitle.to_string(),
            keywords: action.keywords.iter().map(|word| word.to_string()).collect(),
            icon_key: action.icon_key.to_string(),
            icon: None,
            target: Target::Catalog(action.uri.unwrap_or_default().to_string()),
        };
        Arc::new(ActionIndex::new(catalog::ACTIONS.iter().map(action).collect()))
    });
    Some(INDEX.clone())
}

pub fn accept_intent(query: &str, action_id: &str, store: &IntentStore) -> Result<(), String> {
    store.remember(query, action_id)
}

pub fn focus_window(hwnd: i64) -> Result<(), String> {
    open_windows::focus(hwnd)
}

/// The rows of the matches (best first). `apps` are the app rows of the query.
fn rank_actions<'a>(
    matches: impl Iterator<Item = ActionMatch<'a>>,
    apps: &[Phase1Hit],
    intent_id: Option<&str>,
) -> Vec<Phase1Hit> {
    // The settings index repeats some curated actions and tools ("Night
    // light", "Device Manager") and has more than one title for most pages
    // ("Display", "Display settings"); show each title and each page once, best
    // score first. A tool that has a Start Menu shortcut is in the Apps section already.
    let app_titles: Vec<String> = apps.iter().map(|app| app.title.to_lowercase()).collect();
    let mut titles: Vec<String> = Vec::new();
    let mut pages: Vec<&str> = Vec::new();
    let mut hits: Vec<Phase1Hit> = matches
        .filter(|found| {
            let title = found.entry.title().to_lowercase();
            if found.entry.kind() == ActionKind::Tool && app_titles.contains(&title) || titles.contains(&title) {
                return false;
            }
            titles.push(title);
            let page = found.entry.page();
            if page.is_some_and(|page| pages.contains(&page)) {
                return false;
            }
            pages.extend(page);
            true
        })
        .take(ACTION_LIMIT)
        .enumerate()
        .take_while(|(row, found)| *row < LOOSE_ACTION_LIMIT || MatchClass::of(found.score()) >= MatchClass::Start)
        .map(|(_, found)| found.entry.hit(found.score()))
        .collect();

    if let Some(action) = intent_id.and_then(catalog::get) {
        hits.retain(|hit| hit.action_id.as_deref() != Some(action.id));
        hits.insert(0, intent_hit(action));
        hits.truncate(ACTION_LIMIT);
    }
    hits
}

/// True for a shortcut that removes an app ("Uninstall CMake", "EPSON L3150
/// Series Printer Uninstall"), not for an app such as Revo Uninstaller.
fn is_uninstaller(title: &str) -> bool {
    let is_verb = |word: Option<&str>| word.is_some_and(|word| word.eq_ignore_ascii_case("uninstall"));
    is_verb(title.split_whitespace().next()) || is_verb(title.split_whitespace().next_back())
}

fn cap_app(query: &score::Query, app: &AppEntry, score: i32) -> i32 {
    let cap = if matches!(app.source.as_str(), "programs" | "appPaths" | "applications") {
        EXECUTABLE_CAP
    } else if is_uninstaller(&app.name) && !query.has_word_start("unin") {
        UNINSTALLER_CAP
    } else {
        return score;
    };
    score.min(cap)
}

/// Apps of one match class go by launch count first, then by score. A launched
/// app never passes an app of a higher class.
fn rank_apps<'a>(matches: impl Iterator<Item = AppMatch<'a>>, launches: &LaunchStore) -> Vec<Phase1Hit> {
    let mut ranked: Vec<(MatchClass, u32, AppMatch)> =
        matches.map(|found| (MatchClass::of(found.score), launches.boost(&found.app.app_id), found)).collect();
    ranked.sort_by(|(left_class, left_boost, left), (right_class, right_boost, right)| {
        right_class
            .cmp(left_class)
            .then_with(|| right_boost.cmp(left_boost))
            .then_with(|| right.score.cmp(&left.score))
            .then_with(|| right.source.cmp(&left.source))
            .then_with(|| left.app.normalized_name.cmp(&right.app.normalized_name))
    });
    // Two names of one program ("Magnify" and "Magnifier"): the better one.
    let mut programs = HashSet::new();
    ranked
        .into_iter()
        .filter(|(_, _, found)| match &found.app.path {
            Some(path) if found.app.args.is_none() => programs.insert(path.to_lowercase()),
            _ => true,
        })
        .take(APP_LIMIT)
        .map(|(_, _, found)| app_hit(found.app, found.score))
        .collect()
}

/// The action that the wording asks for (`jev`).
fn intent_hit(action: &catalog::TypedAction) -> Phase1Hit {
    Phase1Hit {
        id: format!("action::{}", action.id),
        kind: Phase1Kind::Action,
        title: action.title.to_string(),
        subtitle: format!("{} · from your wording", action.subtitle),
        score: INTENT_SCORE,
        action_id: Some(action.id.to_string()),
        uri: action.uri.map(str::to_string),
        icon_key: Some(action.icon_key.to_string()),
        ..Default::default()
    }
}

fn app_hit(app: &AppEntry, score: i32) -> Phase1Hit {
    Phase1Hit {
        id: format!("app::{}", app.app_id),
        kind: Phase1Kind::App,
        title: app.name.clone(),
        subtitle: "Application".to_string(),
        score,
        app_id: Some(app.app_id.clone()),
        path: app.path.clone(),
        hwnd: None,
        action_id: None,
        uri: None,
        icon_key: None,
        icon: None,
        source: Some(app.source.clone()),
    }
}

fn window_hit(window: &OpenWindow, score: i32) -> Phase1Hit {
    let subtitle = if window.process_name.is_empty() {
        "Open window".to_string()
    } else {
        format!("Open window · {}", window.process_name)
    };
    Phase1Hit {
        id: format!("window::{}", window.hwnd),
        kind: Phase1Kind::Window,
        title: window.title.clone(),
        subtitle,
        score,
        app_id: None,
        path: None,
        hwnd: Some(window.hwnd),
        action_id: None,
        uri: None,
        icon_key: Some("window".to_string()),
        icon: None,
        source: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, keywords: &[&str]) -> AppEntry {
        AppEntry {
            name: name.to_string(),
            normalized_name: name.to_lowercase(),
            app_id: format!("id-{name}"),
            icon: None,
            path: None,
            args: None,
            working_directory: None,
            location: None,
            aumid: None,
            source: "startMenu".to_string(),
            keywords: keywords.iter().map(|word| word.to_string()).collect(),
        }
    }

    fn search_apps(query: &str, apps: &[AppEntry], launches: &LaunchStore) -> Vec<Phase1Hit> {
        let query = score::Query::new(query);
        let apps = AppList::new(apps.to_vec());
        let scores = apps.search(&query, &QueryKey::of(&query), |app, score| cap_app(&query, app, score));
        rank_apps(apps.matches(&scores), launches)
    }

    fn phase1_apps(query: &str, apps: &[AppEntry]) -> Vec<Phase1Hit> {
        phase1(query, &AppList::new(apps.to_vec()), &[], &IntentStore::new(), &LaunchStore::new()).apps
    }

    fn ranked(query: &str, apps: &[AppEntry], launches: &LaunchStore) -> Vec<String> {
        search_apps(query, apps, launches)
            .into_iter()
            .map(|hit| hit.title)
            .collect()
    }

    fn launched(names: &[(&str, usize)]) -> LaunchStore {
        let store = LaunchStore::new();
        for (name, times) in names {
            for _ in 0..*times {
                store.record(&format!("id-{name}")).unwrap();
            }
        }
        store
    }

    #[test]
    fn a_launched_app_beats_an_unlaunched_app_in_the_same_tier() {
        // Both titles start with "note": the same tier and the same score.
        let apps = [app("Notepad", &[]), app("Notes", &[])];
        assert_eq!(ranked("note", &apps, &LaunchStore::new()), ["Notepad", "Notes"]);
        assert_eq!(ranked("note", &apps, &launched(&[("Notes", 1)])), ["Notes", "Notepad"]);
    }

    #[test]
    fn more_launches_rank_higher_in_a_tier() {
        let apps = [app("Notepad", &[]), app("Notes", &[]), app("Notion", &[])];
        let store = launched(&[("Notepad", 1), ("Notes", 7), ("Notion", 3)]);
        assert_eq!(ranked("no", &apps, &store), ["Notes", "Notion", "Notepad"]);
    }

    #[test]
    fn a_launched_app_never_passes_a_whole_title_match() {
        let apps = [app("Code", &[]), app("Code Helper", &[])];
        let store = launched(&[("Code Helper", 500)]);
        assert_eq!(ranked("code", &apps, &store), ["Code", "Code Helper"]);
    }

    #[test]
    fn a_launched_keyword_hit_never_passes_a_title_prefix() {
        let apps = [app("Terminal", &[]), app("Console Host", &["terminal"])];
        let store = launched(&[("Console Host", 500)]);
        assert_eq!(ranked("termi", &apps, &store), ["Terminal", "Console Host"]);
    }

    #[test]
    fn a_launched_substring_match_never_passes_a_title_prefix() {
        let apps = [app("Paint", &[]), app("Microsoft Paint 3D", &[])];
        let store = launched(&[("Microsoft Paint 3D", 500)]);
        assert_eq!(ranked("pain", &apps, &store), ["Paint", "Microsoft Paint 3D"]);
    }

    /// `app` from another source than the Start Menu, with its own id.
    fn from(source: &str, name: &str, keywords: &[&str]) -> AppEntry {
        AppEntry { source: source.into(), app_id: format!("{source}-{name}"), ..app(name, keywords) }
    }

    #[test]
    fn the_typed_name_finds_the_app_people_mean() {
        let apps = [
            app("Codex", &[]),
            app("Visual Studio Code", &["code"]),
            app("Visual Studio", &["devenv"]),
            app("Print Management", &[]),
            app("Task Manager", &[]),
            app("Google Chrome", &["chrome"]),
            app("Start OpenClaw", &["start-openclaw"]),
            app("Steam", &["steam"]),
            app("Notepad", &[]),
        ];
        for (query, first) in [
            ("code", "Visual Studio Code"),
            ("vsc", "Visual Studio Code"),
            ("vs code", "Visual Studio Code"),
            ("code visual", "Visual Studio Code"),
            ("tm", "Task Manager"),
            ("chorme", "Google Chrome"),
            ("staem", "Steam"),
            ("notpad", "Notepad"),
        ] {
            let found = phase1_apps(query, &apps);
            assert_eq!(found.first().map(|hit| hit.title.as_str()), Some(first), "{query}");
        }
    }

    #[test]
    fn an_uninstaller_shows_when_it_is_asked_for() {
        let apps = [app("Uninstall Telegram", &["telegram desktop"]), app("Telegram", &[]), app("Revo Uninstaller", &[])];
        let titles = |query: &str| -> Vec<String> {
            phase1_apps(query, &apps).into_iter().map(|hit| hit.title).collect()
        };
        assert_eq!(titles("telegram"), ["Telegram"]);
        assert_eq!(titles("uninstall telegram"), ["Uninstall Telegram"]);
        assert_eq!(titles("uninstall"), ["Uninstall Telegram", "Revo Uninstaller"]);
        assert_eq!(titles("revo"), ["Revo Uninstaller"]);
    }

    #[test]
    fn a_bare_executable_stays_below_an_app() {
        let apps = [from("appPaths", "VSLauncher", &["vslauncher"]), app("Visual Studio", &[])];
        assert_eq!(ranked("vs", &apps, &LaunchStore::new()), ["Visual Studio", "VSLauncher"]);
    }

    #[test]
    fn the_best_source_stands_for_an_app_whichever_entry_matched() {
        // The palette's list keeps the taskbar entry, so a hit with the other
        // id had no row there.
        let apps = [from("startMenu", "Google Chrome", &["chrome apps"]), from("taskbar", "Google Chrome", &[])];
        let hits = search_apps("chrome apps", &apps, &LaunchStore::new());
        assert_eq!(hits.iter().map(|hit| hit.app_id.as_deref()).collect::<Vec<_>>(), [Some("taskbar-Google Chrome")]);
    }

    #[test]
    fn two_names_of_one_program_show_once() {
        let magnifier = |name: &str| AppEntry { path: Some(r"C:\Windows\System32\Magnify.exe".into()), ..app(name, &["magnify"]) };
        let apps = [magnifier("Magnifier"), magnifier("Magnify")];
        assert_eq!(ranked("magnify", &apps, &LaunchStore::new()), ["Magnify"]);
    }

    #[test]
    fn settings_show_the_page_once_and_no_unrelated_rows() {
        let query =
            |text: &str| phase1(text, &AppList::default(), &[], &IntentStore::new(), &LaunchStore::new()).actions;
        let titles = |text: &str| query(text).into_iter().map(|hit| hit.title).collect::<Vec<_>>();
        assert_eq!(titles("wifi")[0], "Wi-Fi");
        assert_eq!(titles("nightlight")[0], "Night Light");
        assert_eq!(titles("bluetoth")[0], "Bluetooth");
        assert_eq!(titles("lock")[0], "Lock");
        let hits = query("display");
        let mut pages: Vec<_> = hits.iter().filter_map(|hit| hit.uri.clone()).collect();
        let count = pages.len();
        pages.sort();
        pages.dedup();
        assert_eq!(pages.len(), count);
    }

    #[test]
    fn a_window_of_the_named_app_is_a_whole_match() {
        let window = |title: &str, process: &str| OpenWindow { hwnd: 1, title: title.into(), process_name: process.into() };
        let score = |query: &str, title: &str, process: &str| {
            let windows = [window(title, process)];
            let hits = phase1(query, &AppList::default(), &windows, &IntentStore::new(), &LaunchStore::new()).windows;
            hits.first().map_or(MatchClass::Guess, |hit| MatchClass::of(hit.score))
        };
        assert_eq!(score("discord", "general - Discord", "Discord.exe"), MatchClass::Whole);
        assert_eq!(score("google chrome", "Inbox - Google Chrome", "chrome.exe"), MatchClass::Whole);
        // The project in the title is not the app.
        assert_eq!(score("prism", "mod.rs - prism - Visual Studio Code", "Code.exe"), MatchClass::Word);
        assert_eq!(score("tm", "Spotify Premium", "Spotify.exe"), MatchClass::Guess);
    }

    #[test]
    fn the_score_in_the_hit_does_not_change() {
        let apps = [app("Notepad", &[])];
        let plain = search_apps("note", &apps, &LaunchStore::new());
        let boosted = search_apps("note", &apps, &launched(&[("Notepad", 63)]));
        assert_eq!(plain[0].score, boosted[0].score);
    }
}
