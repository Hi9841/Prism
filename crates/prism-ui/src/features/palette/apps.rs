//! The apps of the palette: one entry for each name, in name order, each with
//! its row. A list is made once for each scan, and every rebuild of the
//! sections shares its rows.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use prism_core::query::AppList;

use crate::features::palette::sections::app_palette_item;
use crate::lib::emoji::locale_compare;
use crate::lib::types::{AppEntry, PaletteItem};

#[derive(Default)]
pub struct PaletteApps {
    list: Arc<AppList>,
    /// The place of each app in `list`, in name order.
    order: Vec<usize>,
    rows: Vec<Rc<PaletteItem>>,
    /// No `SharedString`: its hash is not the hash of its text, so a lookup by
    /// `&str` never finds one.
    by_id: HashMap<Arc<str>, usize>,
}

impl PaletteApps {
    pub fn new(list: Arc<AppList>) -> Self {
        let mut order = one_for_each_name(&list);
        order.sort_by(|a, b| locale_compare(&list[*a].name, &list[*b].name));
        let rows: Vec<Rc<PaletteItem>> = order.iter().map(|&place| Rc::new(app_palette_item(&list[place]))).collect();
        let id = |row: &PaletteItem| Arc::<str>::from(row.app_id().cloned().unwrap_or_default());
        let by_id = rows.iter().enumerate().map(|(index, row)| (id(row), index)).collect();
        Self { list, order, rows, by_id }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &AppEntry> {
        self.order.iter().map(|&place| &self.list[place])
    }

    pub fn rows(&self) -> &[Rc<PaletteItem>] {
        &self.rows
    }

    pub fn row(&self, app_id: &str) -> Option<&Rc<PaletteItem>> {
        self.by_id.get(app_id).map(|&index| &self.rows[index])
    }

    pub fn entry(&self, app_id: &str) -> Option<&AppEntry> {
        self.by_id.get(app_id).map(|&index| &self.list[self.order[index]])
    }
}

/// Windows lists most apps in more than one place: the entry from the best
/// source stands for the name.
fn one_for_each_name(apps: &[AppEntry]) -> Vec<usize> {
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

fn source_priority(source: &str) -> i32 {
    if source.is_empty() { 0 } else { prism_vocab::source_rank(source) }
}

fn normalize_text(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_is_found_by_its_id_and_shows_once() {
        let app = |name: &str, source: &str| AppEntry {
            name: name.into(),
            normalized_name: name.to_lowercase(),
            app_id: format!("{source}|{name}"),
            source: source.into(),
            ..Default::default()
        };
        let list = [app("Paint 10", "programs"), app("Paint 2", "startMenu"), app("Paint 10", "taskbar"), app("Edge", "")];
        let apps = PaletteApps::new(Arc::new(AppList::new(list.to_vec())));
        let ids: Vec<&str> = apps.iter().map(|app| app.app_id.as_str()).collect();
        assert_eq!(ids, ["|Edge", "startMenu|Paint 2", "taskbar|Paint 10"]);
        for id in ids {
            assert_eq!(apps.entry(id).map(|app| app.app_id.as_str()), Some(id));
            assert_eq!(apps.row(id).and_then(|row| row.app_id()).map(|found| found.as_ref()), Some(id));
        }
        assert!(apps.row("programs|Paint 10").is_none());
    }
}
