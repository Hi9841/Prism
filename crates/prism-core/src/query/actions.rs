//! The entries of one source of action hits (the catalog, the Windows tools,
//! the settings of Windows), packed for a search on each keystroke: one text
//! for all of them, and one key for each title and each keyword list.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use serde::{Deserialize, Serialize};

use super::keys::{KeywordKey, QueryKey, TitleKey};
use super::score::{self, Query};
use super::{Phase1Hit, Phase1Kind};

/// Windows writes broad synonym lists for its settings ("screen saver" is a
/// keyword of an energy page). A keyword hit stays below any title that has
/// the words of the query (800 and up).
const SETTING_KEYWORD_CAP: i32 = 799;

/// The actions that match a query, best first.
#[derive(Default)]
pub(super) struct Found<'a> {
    /// A heap: one letter matches hundreds of titles, and only the first show.
    matches: BinaryHeap<ActionMatch<'a>>,
    /// The settings whose keywords are not read yet. Their keywords give at
    /// most `SETTING_KEYWORD_CAP`: the list of a common word is full of better
    /// rows before one of them can show.
    unread: Vec<ActionMatch<'a>>,
    added: usize,
}

pub(super) struct ActionMatch<'a> {
    /// `None`: only the keywords can match.
    title_score: Option<i32>,
    title: &'a str,
    /// The place among the matches: on an equal title, the earlier source stays.
    order: usize,
    pub entry: ActionEntry<'a>,
}

impl<'a> Found<'a> {
    fn add(&mut self, entry: ActionEntry<'a>, score: Option<i32>) {
        self.add_with(entry, score, false);
    }

    fn add_with(&mut self, entry: ActionEntry<'a>, score: Option<i32>, unread_keywords: bool) {
        let order = self.added;
        self.added += 1;
        let found = ActionMatch { title_score: score, title: entry.title(), order, entry };
        if unread_keywords {
            self.unread.push(found);
        } else if score.is_some() {
            self.matches.push(found);
        }
    }

    /// The best score, when it is more than the keywords of a setting give.
    pub fn best(&self) -> i32 {
        self.matches.peek().map_or(0, ActionMatch::score)
    }

    /// The next best match.
    pub fn next(&mut self, query: &Query) -> Option<ActionMatch<'a>> {
        if self.best() <= SETTING_KEYWORD_CAP {
            for mut found in self.unread.drain(..) {
                let keyword = query.best_keyword(found.entry.keywords(), SETTING_KEYWORD_CAP);
                found.title_score = found.title_score.max(keyword.map(|score| score.min(SETTING_KEYWORD_CAP)));
                if found.title_score.is_some() {
                    self.matches.push(found);
                }
            }
        }
        self.matches.pop()
    }
}

impl ActionMatch<'_> {
    pub fn score(&self) -> i32 {
        self.title_score.unwrap_or(0)
    }
}

impl Ord for ActionMatch<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        let is_curated = |found: &Self| found.entry.kind() == ActionKind::Curated;
        self.score()
            .cmp(&other.score())
            // The curated actions go before the entries that Windows lists.
            .then_with(|| is_curated(self).cmp(&is_curated(other)))
            // The query is more of a short title than of a long one.
            .then_with(|| other.title.len().cmp(&self.title.len()))
            .then_with(|| other.title.cmp(self.title))
            .then_with(|| other.order.cmp(&self.order))
    }
}

impl PartialOrd for ActionMatch<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for ActionMatch<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for ActionMatch<'_> {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ActionKind {
    /// Prism's own actions (`catalog`).
    Curated,
    Tool,
    /// A page of the Settings app or of Windows Security.
    Page,
    /// A Control Panel task: it lists with the Windows tools.
    Task,
}

/// What an entry opens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Target {
    /// The catalog knows what its action does. The text is its Settings URI,
    /// or empty.
    Catalog(String),
    Uri(String),
    Command { file: String, parameters: Option<String> },
    ControlPanel(String),
    /// Some Windows Tools have shell-only parsing names that `ShellExecuteW`
    /// does not take, so the absolute PIDL (as base64) opens them.
    ShellItem { pidl: String, parameter: String },
}

/// One entry, as its source makes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Action {
    pub kind: ActionKind,
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub keywords: Vec<String>,
    pub icon_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub target: Target,
}

/// A part of the text of an index.
#[derive(Clone, Copy, Debug, Default)]
struct Span {
    start: u32,
    end: u32,
}

#[derive(Clone, Copy, Debug)]
enum TargetKind {
    Catalog,
    Uri,
    Command,
    CommandWithParameters,
    ControlPanel,
    ShellItem,
}

#[derive(Clone, Copy, Debug)]
struct Row {
    kind: ActionKind,
    /// The title is a whole sentence (see [`is_sentence`]).
    sentence: bool,
    target_kind: TargetKind,
    id: Span,
    title: Span,
    subtitle: Span,
    /// One keyword a line.
    keywords: Span,
    icon_key: Span,
    target: [Span; 2],
}

#[derive(Debug, Default)]
pub struct ActionIndex {
    text: Box<str>,
    rows: Box<[Row]>,
    titles: Box<[TitleKey]>,
    keywords: Box<[KeywordKey]>,
    icons: Box<[Option<Box<str>>]>,
}

/// Appends texts to one text. The short ones that repeat (subtitles, icon
/// names, `control.exe`) are in it once.
#[derive(Default)]
struct Packer {
    text: String,
    repeated: Vec<(String, Span)>,
}

impl Packer {
    fn add(&mut self, text: &str) -> Span {
        let start = self.text.len() as u32;
        self.text.push_str(text);
        Span { start, end: self.text.len() as u32 }
    }

    fn add_once(&mut self, text: &str) -> Span {
        if let Some((_, span)) = self.repeated.iter().find(|(known, _)| known == text) {
            return *span;
        }
        let span = self.add(text);
        self.repeated.push((text.to_string(), span));
        span
    }
}

/// The settings index has whole sentences as titles ("Keep the mouse indicator
/// on until I click or press Esc"). The first word of one is no name, as in
/// "Google Keep".
fn is_sentence(title: &str) -> bool {
    title.split_whitespace().nth(4).is_some()
}

impl ActionIndex {
    pub(crate) fn new(actions: Vec<Action>) -> Self {
        let mut packer = Packer::default();
        let mut rows = Vec::with_capacity(actions.len());
        let mut titles = Vec::with_capacity(actions.len());
        let mut keywords = Vec::with_capacity(actions.len());
        let mut icons = Vec::with_capacity(actions.len());
        for action in actions {
            titles.push(TitleKey::of(&action.title));
            keywords.push(KeywordKey::of(action.keywords.iter().map(String::as_str)));
            icons.push(action.icon.map(String::into_boxed_str));
            let (target_kind, target) = match &action.target {
                Target::Catalog(uri) => (TargetKind::Catalog, [packer.add(uri), Span::default()]),
                Target::Uri(uri) => (TargetKind::Uri, [packer.add(uri), Span::default()]),
                Target::Command { file, parameters: None } => {
                    (TargetKind::Command, [packer.add_once(file), Span::default()])
                }
                Target::Command { file, parameters: Some(parameters) } => {
                    (TargetKind::CommandWithParameters, [packer.add_once(file), packer.add(parameters)])
                }
                Target::ControlPanel(applet) => (TargetKind::ControlPanel, [packer.add(applet), Span::default()]),
                Target::ShellItem { pidl, parameter } => (TargetKind::ShellItem, [packer.add(pidl), packer.add(parameter)]),
            };
            rows.push(Row {
                kind: action.kind,
                sentence: is_sentence(&action.title),
                target_kind,
                id: packer.add(&action.id),
                title: packer.add(&action.title),
                subtitle: packer.add_once(&action.subtitle),
                keywords: packer.add(&action.keywords.join("\n")),
                icon_key: packer.add_once(&action.icon_key),
                target,
            });
        }
        Self {
            text: packer.text.into(),
            rows: rows.into(),
            titles: titles.into(),
            keywords: keywords.into(),
            icons: icons.into(),
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = ActionEntry<'_>> {
        (0..self.rows.len()).map(|row| ActionEntry { index: self, row })
    }

    pub(crate) fn find(&self, id: &str) -> Option<ActionEntry<'_>> {
        self.iter().find(|entry| entry.id() == id)
    }

    /// Adds the entries that match, in the order of the source.
    pub(super) fn search<'a>(&'a self, query: &Query, key: &QueryKey, found: &mut Found<'a>) {
        key.scan(&self.titles, &self.keywords, |row, title, keywords| {
            let entry = ActionEntry { index: self, row };
            let text = if title { entry.title() } else { "" };
            match entry.kind() {
                ActionKind::Curated | ActionKind::Tool => {
                    let keywords = if keywords { entry.keywords() } else { "" };
                    found.add(entry, query.score_with_keywords(text, keywords.lines()));
                }
                ActionKind::Page | ActionKind::Task => {
                    let mut score = query.score(text);
                    if entry.row().sentence {
                        score = score.map(|score| score.min(score::KEYWORD_CAP));
                    }
                    // A title that beats every keyword needs no walk through the list.
                    let keywords = keywords && score.is_none_or(|score| score < SETTING_KEYWORD_CAP);
                    found.add_with(entry, score, keywords);
                }
            }
        });
    }

    /// Adds the entries whose title has the query with a typing error.
    pub(super) fn search_typos<'a>(&'a self, query: &Query, key: &QueryKey, found: &mut Found<'a>) {
        for (row, title) in self.titles.iter().enumerate() {
            if key.allows_typos(title) {
                let entry = ActionEntry { index: self, row };
                found.add(entry, query.typo_score(entry.title()));
            }
        }
    }
}

/// One entry of an index.
#[derive(Clone, Copy, Debug)]
pub struct ActionEntry<'a> {
    index: &'a ActionIndex,
    row: usize,
}

impl<'a> ActionEntry<'a> {
    fn row(&self) -> &'a Row {
        &self.index.rows[self.row]
    }

    fn text(&self, span: Span) -> &'a str {
        &self.index.text[span.start as usize..span.end as usize]
    }

    pub fn id(&self) -> &'a str {
        self.text(self.row().id)
    }

    pub fn title(&self) -> &'a str {
        self.text(self.row().title)
    }

    /// The keywords, one a line.
    pub fn keywords(&self) -> &'a str {
        self.text(self.row().keywords)
    }

    pub(crate) fn kind(&self) -> ActionKind {
        self.row().kind
    }

    /// The URI of the Settings page that the entry opens, for display and copy.
    pub(crate) fn page(&self) -> Option<&'a str> {
        let row = self.row();
        let has_page = matches!(row.kind, ActionKind::Curated | ActionKind::Page);
        let is_uri = matches!(row.target_kind, TargetKind::Catalog | TargetKind::Uri);
        (has_page && is_uri).then(|| self.text(row.target[0])).filter(|uri| !uri.is_empty())
    }

    pub(crate) fn target(&self) -> Target {
        let row = self.row();
        let text = |part: usize| self.text(row.target[part]).to_string();
        match row.target_kind {
            TargetKind::Catalog => Target::Catalog(text(0)),
            TargetKind::Uri => Target::Uri(text(0)),
            TargetKind::Command => Target::Command { file: text(0), parameters: None },
            TargetKind::CommandWithParameters => Target::Command { file: text(0), parameters: Some(text(1)) },
            TargetKind::ControlPanel => Target::ControlPanel(text(0)),
            TargetKind::ShellItem => Target::ShellItem { pidl: text(0), parameter: text(1) },
        }
    }

    pub(super) fn hit(&self, score: i32) -> Phase1Hit {
        let row = self.row();
        let id = self.id();
        Phase1Hit {
            id: format!("action::{id}"),
            kind: Phase1Kind::Action,
            title: self.title().to_string(),
            subtitle: self.text(row.subtitle).to_string(),
            score,
            action_id: Some(id.to_string()),
            uri: self.page().map(str::to_string),
            icon_key: Some(self.text(row.icon_key).to_string()),
            icon: self.index.icons[self.row].as_deref().map(str::to_string),
            source: matches!(row.kind, ActionKind::Tool | ActionKind::Task)
                .then(|| prism_vocab::WINDOWS_TOOL_SOURCE.to_string()),
            ..Default::default()
        }
    }
}
