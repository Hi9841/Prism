//! The palette's own search, over the lists that Phase 1 does not have (Quick
//! Access) and over the apps while its reply is on the way. The scores are
//! Phase 1's (`prism_core::query::score`), so that the sections compare.

use std::collections::HashMap;

use prism_core::query::score::Query;

use crate::lib::types::{AppEntry, PaletteItem};

/// The Quick Access items that match, best first, with their scores.
pub fn search_items<'a>(items: &'a [PaletteItem], query: &Query, limit: usize) -> Vec<(&'a PaletteItem, i32)> {
    best(items, limit, |item| query.score_with_keywords(&item.title, item.keywords.iter().flatten()))
}

pub fn search_apps<'a>(apps: &'a [AppEntry], query: &Query, limit: usize) -> Vec<(&'a AppEntry, i32)> {
    best(apps, limit, |app| query.score_with_keywords(&app.name, &app.keywords))
}

fn best<T>(entries: &[T], limit: usize, score: impl Fn(&T) -> Option<i32>) -> Vec<(&T, i32)> {
    let mut hits: Vec<(&T, i32)> = entries.iter().filter_map(|entry| Some((entry, score(entry)?))).collect();
    hits.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
    hits.truncate(limit);
    hits
}

fn dedupe_indices(apps: &[AppEntry]) -> Vec<usize> {
    let mut order: Vec<String> = Vec::new();
    let mut preferred: HashMap<String, usize> = HashMap::new();
    for (i, app) in apps.iter().enumerate() {
        let key = if !app.normalized_name.is_empty() {
            app.normalized_name.clone()
        } else {
            normalize_text(&app.name)
        };
        if key.is_empty() {
            continue;
        }
        match preferred.get(&key) {
            None => {
                order.push(key.clone());
                preferred.insert(key, i);
            }
            Some(&current) => {
                if source_priority(&app.source) > source_priority(&apps[current].source) {
                    preferred.insert(key, i);
                }
            }
        }
    }
    order.iter().map(|key| preferred[key]).collect()
}

pub fn dedupe_apps(apps: &[AppEntry]) -> Vec<AppEntry> {
    dedupe_indices(apps).into_iter().map(|i| apps[i].clone()).collect()
}

fn source_priority(source: &str) -> i32 {
    if source.is_empty() { 0 } else { prism_vocab::source_rank(source) }
}

fn normalize_text(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect()
}
