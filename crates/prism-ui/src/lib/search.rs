//! The palette's own search, over the lists that Phase 1 does not have (Quick
//! Access) and over the apps while its reply is on the way. The scores are
//! Phase 1's (`prism_core::query::score`), so that the sections compare.

use std::rc::Rc;

use prism_core::query::score::Query;

use crate::lib::types::{AppEntry, PaletteItem};

/// The Quick Access items that match, best first, with their scores.
pub fn search_items<'a>(
    items: &'a [Rc<PaletteItem>],
    query: &Query,
    limit: usize,
) -> Vec<(&'a Rc<PaletteItem>, i32)> {
    best(items, limit, |item| query.score_with_keywords(&item.title, &item.keywords))
}

pub fn search_apps<'a>(
    apps: impl IntoIterator<Item = &'a AppEntry>,
    query: &Query,
    limit: usize,
) -> Vec<(&'a AppEntry, i32)> {
    best(apps, limit, |app| query.score_with_keywords(&app.name, &app.keywords))
}

fn best<'a, T>(
    entries: impl IntoIterator<Item = &'a T>,
    limit: usize,
    score: impl Fn(&T) -> Option<i32>,
) -> Vec<(&'a T, i32)> {
    let mut hits: Vec<(&T, i32)> = entries.into_iter().filter_map(|entry| Some((entry, score(entry)?))).collect();
    hits.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
    hits.truncate(limit);
    hits
}
