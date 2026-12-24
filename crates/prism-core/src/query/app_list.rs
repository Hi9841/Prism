//! The apps of one scan, with what Phase 1 needs to search them on each keystroke.

use std::collections::HashMap;
use std::ops::Deref;

use super::keys::{KeywordKey, QueryKey, TitleKey};
use super::score::Query;
use crate::apps::AppEntry;

#[derive(Debug, Default)]
pub struct AppList {
    apps: Vec<AppEntry>,
    titles: Vec<TitleKey>,
    keywords: Vec<KeywordKey>,
    /// The number of each app's name. Windows lists most apps in more than one
    /// place, and the results show a name once.
    names: Vec<u32>,
    /// For each name, the entry from the best source, which stands for the
    /// name whichever of its entries matched, as in the palette's own list.
    leaders: Vec<u32>,
}

impl Deref for AppList {
    type Target = [AppEntry];

    fn deref(&self) -> &[AppEntry] {
        &self.apps
    }
}

pub(super) struct AppMatch<'a> {
    pub app: &'a AppEntry,
    pub source: i32,
    pub score: i32,
}

/// The best score of each name of the list; `NO_MATCH` for the rest.
pub(super) struct NameScores(Vec<i32>);

const NO_MATCH: i32 = i32::MIN;

impl AppList {
    pub fn new(apps: Vec<AppEntry>) -> Self {
        let mut numbers: HashMap<&str, u32> = HashMap::new();
        let mut names = Vec::with_capacity(apps.len());
        let mut leaders: Vec<u32> = Vec::new();
        let source = |place: usize| prism_vocab::source_rank(&apps[place].source);
        for (place, app) in apps.iter().enumerate() {
            let next = leaders.len() as u32;
            let name = *numbers.entry(app.normalized_name.as_str()).or_insert(next);
            names.push(name);
            if name == next {
                leaders.push(place as u32);
            } else if source(place) > source(leaders[name as usize] as usize) {
                leaders[name as usize] = place as u32;
            }
        }
        let titles = apps.iter().map(|app| TitleKey::of(&app.name)).collect();
        let keywords = apps.iter().map(|app| KeywordKey::of(app.keywords.iter().map(String::as_str))).collect();
        Self { titles, keywords, names, leaders, apps }
    }

    pub(super) fn search(&self, query: &Query, key: &QueryKey, cap: impl Fn(&AppEntry, i32) -> i32) -> NameScores {
        let mut scores = NameScores(vec![NO_MATCH; self.leaders.len()]);
        key.scan(&self.titles, &self.keywords, |place, title, keywords| {
            let app = &self.apps[place];
            // A part that its key rules out would score nothing.
            let name = if title { app.name.as_str() } else { "" };
            let list = if keywords { app.keywords.as_slice() } else { &[] };
            if let Some(score) = query.score_with_keywords(name, list) {
                self.add(&mut scores, place, cap(app, score));
            }
        });
        scores
    }

    /// Adds the names that have the query with a typing error.
    pub(super) fn search_typos(
        &self,
        query: &Query,
        key: &QueryKey,
        cap: impl Fn(&AppEntry, i32) -> i32,
        scores: &mut NameScores,
    ) {
        for (place, _) in self.titles.iter().enumerate().filter(|(_, title)| key.allows_typos(title)) {
            let app = &self.apps[place];
            if let Some(score) = query.typo_score(&app.name) {
                self.add(scores, place, cap(app, score));
            }
        }
    }

    fn add(&self, scores: &mut NameScores, place: usize, score: i32) {
        let best = &mut scores.0[self.names[place] as usize];
        *best = score.max(*best);
    }

    /// The apps that match, one for each name.
    pub(super) fn matches<'a>(&'a self, scores: &'a NameScores) -> impl Iterator<Item = AppMatch<'a>> {
        self.leaders.iter().zip(&scores.0).filter(|(_, score)| **score != NO_MATCH).map(|(&place, &score)| {
            let app = &self.apps[place as usize];
            AppMatch { app, source: prism_vocab::source_rank(&app.source), score }
        })
    }
}

impl NameScores {
    pub(super) fn best(&self) -> i32 {
        self.0.iter().copied().max().unwrap_or(0).max(0)
    }
}
