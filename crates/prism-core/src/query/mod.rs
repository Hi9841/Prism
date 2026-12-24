//! Two-phase palette query.
//!
//! Phase 1 is in-process: open windows, Start Menu / UWP apps,
//! and the typed action catalog (plus Jev phrase mapping).
//! Phase 2 is SQLite FTS5 file search and stays on `search_files`.

mod catalog;
mod jev;
mod launches;
mod open_windows;
pub mod score;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::apps::AppEntry;
use crate::settings_index::SettingEntry;
use crate::windows_tools::WindowsTool;
use serde::{Deserialize, Serialize};
use score::MatchClass;

pub use jev::IntentStore;
pub use launches::LaunchStore;
pub use open_windows::list as list_open_windows;
pub use open_windows::OpenWindow;

const WINDOW_LIMIT: usize = 8;
const APP_LIMIT: usize = 6;
const ACTION_LIMIT: usize = 16;
/// Past this many rows, only titles that start with the query add rows: the
/// settings index has long titles, and a common word is in dozens of them.
const LOOSE_ACTION_LIMIT: usize = 8;
/// Windows writes broad synonym lists for its settings ("screen saver" is a
/// keyword of an energy page). A keyword hit stays below any title that has
/// the words of the query (800 and up).
const SETTING_KEYWORD_CAP: i32 = 799;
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
    pub icon: Option<String>,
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
    apps: &[AppEntry],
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

    // Prepared once: one keystroke scores it against every title and keyword.
    let prepared = score::Query::new(&query_lower);
    let window_hits = open_windows::search(&prepared, windows, WINDOW_LIMIT)
        .into_iter()
        .map(|(window, score)| window_hit(window, score))
        .collect();
    let mut ranked_apps = match_apps(apps, |app| app_score(&prepared, app));
    let mut actions = match_actions(&prepared, false);
    let mut best = best_score(&ranked_apps, &actions);
    if best < TYPOS_BELOW && intent_action_id.is_none() {
        for typo in match_apps(apps, |app| Some(cap_app(&prepared, app, prepared.typo_score(&app.name)?))) {
            match ranked_apps.iter_mut().find(|hit| hit.app.normalized_name == typo.app.normalized_name) {
                Some(hit) => hit.score = hit.score.max(typo.score),
                None => ranked_apps.push(typo),
            }
        }
        // A title that matches both ways shows once, with the better score.
        actions.extend(match_actions(&prepared, true));
        best = best_score(&ranked_apps, &actions);
    }
    if best >= score::WORD_MATCH {
        ranked_apps.retain(|hit| hit.score >= NOISE_BELOW_WORD);
        actions.retain(|hit| hit.score >= NOISE_BELOW_WORD);
    }
    let app_hits = rank_apps(ranked_apps, launches);
    let actions = rank_actions(actions, &app_hits, intent_action_id.as_deref());

    Phase1Response {
        query: trimmed.to_string(),
        windows: window_hits,
        apps: app_hits,
        actions,
        intent_action_id,
    }
}

fn best_score(apps: &[AppMatch], actions: &[ActionMatch]) -> i32 {
    apps.iter().map(|hit| hit.score).chain(actions.iter().map(|hit| hit.score)).max().unwrap_or(0)
}

/// A source of action hits. Phase 1 search, `execute` and the backend start
/// all walk `ACTION_SOURCES`, so a new source is one entry there. The ids of
/// the sources do not overlap (`settings.*`, `windows.*` / `control-panel::*`,
/// `settings-index::*`).
pub(crate) struct ActionSource {
    /// Builds the source's index at start, off the UI thread.
    pub(crate) warm: Option<fn()>,
    /// Adds the source's hits for one query; with `true`, only the titles that
    /// have it with a typing error.
    search: fn(&score::Query, bool, &mut Vec<ActionMatch>),
    /// Runs the source's action `id`; `None` when `id` is not the source's.
    execute: fn(&str) -> Option<Result<(), String>>,
}

/// In search order: on an equal score and title, the earlier source's hit stays.
pub(crate) const ACTION_SOURCES: [ActionSource; 3] = [
    ActionSource { warm: None, search: search_catalog, execute: execute_catalog },
    ActionSource { warm: Some(crate::windows_tools::warm), search: search_tools, execute: crate::windows_tools::execute },
    ActionSource {
        warm: Some(crate::settings_index::warm),
        search: search_settings,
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

/// One entry of an action source that matches. The row is built only for the
/// matches that show: a tool's icon is a data URL of some 10 KB.
struct ActionMatch {
    score: i32,
    entry: ActionEntry,
}

enum ActionEntry {
    Catalog(&'static catalog::TypedAction),
    Tool(Arc<Vec<WindowsTool>>, usize),
    Setting(Arc<Vec<SettingEntry>>, usize),
}

impl ActionEntry {
    fn title(&self) -> &str {
        match self {
            Self::Catalog(action) => action.title,
            Self::Tool(tools, index) => &tools[*index].title,
            Self::Setting(settings, index) => &settings[*index].title,
        }
    }

    /// The Settings page that the action opens.
    fn page(&self) -> Option<&str> {
        match self {
            Self::Catalog(action) => action.uri,
            Self::Tool(..) => None,
            Self::Setting(settings, index) => settings[*index].uri(),
        }
    }

    /// The curated actions go before the entries that Windows lists.
    fn is_curated(&self) -> bool {
        matches!(self, Self::Catalog(_))
    }

    fn is_tool(&self) -> bool {
        matches!(self, Self::Tool(..))
    }

    fn hit(&self, score: i32) -> Phase1Hit {
        match self {
            Self::Catalog(action) => action_hit(action, score, false),
            Self::Tool(tools, index) => tool_hit(&tools[*index], score),
            Self::Setting(settings, index) => setting_hit(&settings[*index], score),
        }
    }
}

fn search_catalog(query: &score::Query, typos: bool, hits: &mut Vec<ActionMatch>) {
    for action in catalog::ACTIONS {
        let score = match typos {
            true => query.typo_score(action.title),
            false => query.score_with_keywords(action.title, action.keywords),
        };
        hits.extend(score.map(|score| ActionMatch { score, entry: ActionEntry::Catalog(action) }));
    }
}

fn search_tools(query: &score::Query, typos: bool, hits: &mut Vec<ActionMatch>) {
    let Some(tools) = crate::windows_tools::cached() else { return };
    for (index, tool) in tools.iter().enumerate() {
        let score = match typos {
            true => query.typo_score(&tool.title),
            false => query.score_with_keywords(&tool.title, &tool.keywords),
        };
        hits.extend(score.map(|score| ActionMatch { score, entry: ActionEntry::Tool(tools.clone(), index) }));
    }
}

/// The settings index has whole sentences as titles ("Keep the mouse indicator
/// on until I click or press Esc"). The first word of one is no name, as in
/// "Google Keep".
fn is_sentence(title: &str) -> bool {
    title.split_whitespace().nth(4).is_some()
}

fn setting_score(query: &score::Query, setting: &SettingEntry) -> Option<i32> {
    let mut title = query.score(&setting.title);
    if is_sentence(&setting.title) {
        title = title.map(|score| score.min(score::KEYWORD_CAP));
    }
    // A title that beats every keyword needs no walk through the list.
    if title.is_some_and(|score| score >= SETTING_KEYWORD_CAP) {
        return title;
    }
    title.max(setting.keywords.iter().filter_map(|keyword| query.keyword_score(keyword)).max().map(|score| score.min(SETTING_KEYWORD_CAP)))
}

fn search_settings(query: &score::Query, typos: bool, hits: &mut Vec<ActionMatch>) {
    let Some(settings) = crate::settings_index::cached() else { return };
    for (index, setting) in settings.iter().enumerate() {
        let score = if typos { query.typo_score(&setting.title) } else { setting_score(query, setting) };
        hits.extend(score.map(|score| ActionMatch { score, entry: ActionEntry::Setting(settings.clone(), index) }));
    }
}

pub fn accept_intent(query: &str, action_id: &str, store: &IntentStore) -> Result<(), String> {
    store.remember(query, action_id)
}

pub fn focus_window(hwnd: i64) -> Result<(), String> {
    open_windows::focus(hwnd)
}

fn match_actions(query: &score::Query, typos: bool) -> Vec<ActionMatch> {
    let mut matches = Vec::new();
    for source in &ACTION_SOURCES {
        (source.search)(query, typos, &mut matches);
    }
    matches
}

/// The rows of the matches, best first. `apps` are the app rows of the query.
fn rank_actions(mut matches: Vec<ActionMatch>, apps: &[Phase1Hit], intent_id: Option<&str>) -> Vec<Phase1Hit> {
    matches.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.entry.is_curated().cmp(&left.entry.is_curated()))
            // The query is more of a short title than of a long one.
            .then_with(|| left.entry.title().len().cmp(&right.entry.title().len()))
            .then_with(|| left.entry.title().cmp(right.entry.title()))
    });
    // The settings index repeats some curated actions and tools ("Night
    // light", "Device Manager") and has more than one title for most pages
    // ("Display", "Display settings"); show each title and each page once, best
    // score first. A tool that has a Start Menu shortcut is in the Apps section already.
    let app_titles: HashSet<String> = apps.iter().map(|app| app.title.to_lowercase()).collect();
    let mut titles = HashSet::new();
    let mut pages = HashSet::new();
    let mut hits: Vec<Phase1Hit> = matches
        .iter()
        .filter(|found| {
            let title = found.entry.title().to_lowercase();
            !(found.entry.is_tool() && app_titles.contains(&title))
                && titles.insert(title)
                && found.entry.page().is_none_or(|page| pages.insert(page))
        })
        .take(ACTION_LIMIT)
        .enumerate()
        .take_while(|(row, found)| *row < LOOSE_ACTION_LIMIT || MatchClass::of(found.score) >= MatchClass::Start)
        .map(|(_, found)| found.entry.hit(found.score))
        .collect();

    if let Some(action) = intent_id.and_then(catalog::get) {
        hits.retain(|hit| hit.action_id.as_deref() != Some(action.id));
        hits.insert(0, action_hit(action, INTENT_SCORE, true));
        hits.truncate(ACTION_LIMIT);
    }
    hits
}

struct AppMatch<'a> {
    app: &'a AppEntry,
    source: i32,
    score: i32,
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

fn app_score(query: &score::Query, app: &AppEntry) -> Option<i32> {
    query.score_with_keywords(&app.name, &app.keywords).map(|score| cap_app(query, app, score))
}

/// The apps that match, one for each name: Windows lists most apps in more
/// than one place. The entry from the best source stands for the name, as in
/// the palette's own app list, whichever of its entries matched best.
fn match_apps(apps: &[AppEntry], score: impl Fn(&AppEntry) -> Option<i32>) -> Vec<AppMatch<'_>> {
    let mut scores: HashMap<&str, i32> = HashMap::new();
    for app in apps {
        if let Some(score) = score(app) {
            let best = scores.entry(app.normalized_name.as_str()).or_insert(score);
            *best = score.max(*best);
        }
    }
    let mut matches: Vec<AppMatch> = Vec::new();
    if scores.is_empty() {
        return matches;
    }
    let mut places: HashMap<&str, usize> = HashMap::new();
    for app in apps {
        let name = app.normalized_name.as_str();
        let Some(&score) = scores.get(name) else { continue };
        let source = prism_vocab::source_rank(&app.source);
        match places.get(name) {
            None => {
                places.insert(name, matches.len());
                matches.push(AppMatch { app, source, score });
            }
            Some(&place) if source > matches[place].source => {
                (matches[place].app, matches[place].source) = (app, source);
            }
            Some(_) => {}
        }
    }
    matches
}

/// Apps of one match class go by launch count first, then by score. A launched
/// app never passes an app of a higher class.
fn rank_apps(matches: Vec<AppMatch>, launches: &LaunchStore) -> Vec<Phase1Hit> {
    let mut ranked: Vec<(MatchClass, u32, AppMatch)> = matches
        .into_iter()
        .map(|found| (MatchClass::of(found.score), launches.boost(&found.app.app_id), found))
        .collect();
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

fn action_hit(action: &catalog::TypedAction, score: i32, from_intent: bool) -> Phase1Hit {
    Phase1Hit {
        id: format!("action::{}", action.id),
        kind: Phase1Kind::Action,
        title: action.title.to_string(),
        subtitle: if from_intent {
            format!("{} · from your wording", action.subtitle)
        } else {
            action.subtitle.to_string()
        },
        score,
        app_id: None,
        path: None,
        hwnd: None,
        action_id: Some(action.id.to_string()),
        uri: action.uri.map(str::to_string),
        icon_key: Some(action.icon_key.to_string()),
        icon: None,
        source: None,
    }
}

fn tool_hit(tool: &crate::windows_tools::WindowsTool, score: i32) -> Phase1Hit {
    Phase1Hit {
        id: format!("action::{}", tool.id),
        kind: Phase1Kind::Action,
        title: tool.title.clone(),
        subtitle: tool.subtitle.clone(),
        score,
        app_id: None,
        path: None,
        hwnd: None,
        action_id: Some(tool.id.clone()),
        uri: None,
        icon_key: Some(tool.icon_key.to_string()),
        icon: tool.icon.clone(),
        source: Some(prism_vocab::WINDOWS_TOOL_SOURCE.to_string()),
    }
}

fn setting_hit(setting: &crate::settings_index::SettingEntry, score: i32) -> Phase1Hit {
    // Control Panel tasks list with the Windows tools; pages carry a URI and
    // list under Settings.
    let task = setting.kind == crate::settings_index::SettingKind::Task;
    Phase1Hit {
        id: format!("action::{}", setting.id),
        kind: Phase1Kind::Action,
        title: setting.title.clone(),
        subtitle: setting.subtitle.to_string(),
        score,
        app_id: None,
        path: None,
        hwnd: None,
        action_id: Some(setting.id.clone()),
        uri: setting.uri().map(str::to_string),
        icon_key: Some(setting.icon_key.to_string()),
        icon: None,
        source: task.then(|| prism_vocab::WINDOWS_TOOL_SOURCE.to_string()),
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
        rank_apps(match_apps(apps, |app| app_score(&query, app)), launches)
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
            let found = phase1(query, &apps, &[], &IntentStore::new(), &LaunchStore::new()).apps;
            assert_eq!(found.first().map(|hit| hit.title.as_str()), Some(first), "{query}");
        }
    }

    #[test]
    fn an_uninstaller_shows_when_it_is_asked_for() {
        let apps = [app("Uninstall Telegram", &["telegram desktop"]), app("Telegram", &[]), app("Revo Uninstaller", &[])];
        let titles = |query: &str| -> Vec<String> {
            let found = phase1(query, &apps, &[], &IntentStore::new(), &LaunchStore::new());
            found.apps.into_iter().map(|hit| hit.title).collect()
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
        let query = |text: &str| phase1(text, &[], &[], &IntentStore::new(), &LaunchStore::new()).actions;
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
            let hits = phase1(query, &[], &[window(title, process)], &IntentStore::new(), &LaunchStore::new()).windows;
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
