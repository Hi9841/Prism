//! Launcher fuzzy search over apps and quick-access items.

use std::collections::HashMap;

use crate::lib::types::AppEntry;

pub struct FuzzyHit<'a, T> {
    pub item: &'a T,
    pub score: f64,
}

#[inline]
fn is_word_separator(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '-' | '_' | '.')
}

/// Returns a score (higher is better) when `query` is a subsequence of
/// `target`, or `None` when it is not.
pub fn fuzzy_score(query: &str, target: &str) -> Option<f64> {
    let q: Vec<char> = query.to_lowercase().chars().collect();
    let orig: Vec<char> = target.chars().collect();
    let t: Vec<char> = target.to_lowercase().chars().collect();
    fuzzy_score_core(&q, &t, Some(&orig))
}

fn fuzzy_score_core(q: &[char], t: &[char], boundary_target: Option<&[char]>) -> Option<f64> {
    if q.is_empty() || q.len() > t.len() {
        return None;
    }
    let mut qi = 0usize;
    let mut score = 0.0f64;
    let mut prev: isize = -1;
    let mut consecutive = 0.0f64;

    let mut ti = 0usize;
    while ti < t.len() && qi < q.len() {
        if t[ti] != q[qi] {
            ti += 1;
            continue;
        }
        let mut s = 1.0f64;
        if prev == ti as isize - 1 {
            consecutive += 1.0;
            s += consecutive * 3.0;
        } else {
            consecutive = 0.0;
            s -= 8.0f64.min((ti as isize - prev - 1) as f64 * 0.5);
        }

        if ti == 0 {
            s += 12.0;
        } else if let Some(original) = boundary_target {
            if original.get(ti).is_some_and(|c| c.is_uppercase()) {
                s += 7.0;
            } else if is_word_separator(t[ti - 1]) {
                s += 6.0;
            }
        } else if is_word_separator(t[ti - 1]) {
            s += 6.0;
        }

        score += s;
        prev = ti as isize;
        qi += 1;
        ti += 1;
    }
    if qi < q.len() {
        return None;
    }
    score -= t.len() as f64 * 0.08;
    Some(score)
}

pub trait Searchable {
    fn title(&self) -> &str;
    fn keywords(&self) -> Option<&[String]>;
}

pub fn fuzzy<'a, T: Searchable>(pool: &'a [T], query: &str, limit: usize) -> Vec<FuzzyHit<'a, T>> {
    if query.is_empty() || pool.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut results = Vec::new();
    for item in pool {
        let mut score = fuzzy_score(query, item.title());
        if score.is_none()
            && let Some(keywords) = item.keywords()
        {
            let mut best: Option<f64> = None;
            for kw in keywords {
                if let Some(s) = fuzzy_score(query, kw)
                    && best.is_none_or(|b| s > b)
                {
                    best = Some(s);
                }
            }
            if let Some(best) = best {
                score = Some(best - 3.0);
            }
        }
        if let Some(score) = score {
            results.push(FuzzyHit { item, score });
        }
    }
    results.sort_by(|a, b| b.score.total_cmp(&a.score));
    results.truncate(limit);
    results
}

struct RankedHit<'a> {
    item: &'a AppEntry,
    score: f64,
    rank: i32,
}

fn insert_top_k<'a>(top: &mut Vec<RankedHit<'a>>, hit: RankedHit<'a>, limit: usize) {
    let pos = top.partition_point(|existing| {
        existing.score > hit.score || (existing.score == hit.score && existing.rank >= hit.rank)
    });
    if pos >= limit {
        return;
    }
    top.insert(pos, hit);
    if top.len() > limit {
        top.pop();
    }
}

pub fn fuzzy_apps<'a>(apps: &'a [AppEntry], query: &str, limit: usize, pre_deduped: bool) -> Vec<&'a AppEntry> {
    let q = query.trim();
    if q.is_empty() || limit == 0 {
        return Vec::new();
    }
    let lower = q.to_lowercase();
    let lower_chars: Vec<char> = lower.chars().collect();
    let tokens: Vec<Vec<char>> = lower.split_whitespace().map(|t| t.chars().collect()).collect();
    let normalized_query = normalize_text(&lower);
    let significant_length = normalized_query.chars().count() as f64;
    let minimum_score = if significant_length >= 3.0 {
        24.0f64.min(significant_length * 3.0)
    } else {
        f64::NEG_INFINITY
    };

    let deduped;
    let pool: Vec<&AppEntry> = if pre_deduped {
        apps.iter().collect()
    } else {
        deduped = dedupe_indices(apps);
        deduped.iter().map(|&i| &apps[i]).collect()
    };
    let mut top: Vec<RankedHit> = Vec::with_capacity(limit.min(16));
    for app in pool {
        if let Some(score) = app_score(app, &lower_chars, &tokens, &normalized_query)
            && score >= minimum_score
        {
            insert_top_k(
                &mut top,
                RankedHit { item: app, score, rank: source_priority(&app.source) },
                limit,
            );
        }
    }
    top.into_iter().map(|hit| hit.item).collect()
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

fn app_score(app: &AppEntry, lower_query: &[char], tokens: &[Vec<char>], normalized_query: &str) -> Option<f64> {
    if !app.normalized_name.is_empty() && normalized_query == app.normalized_name {
        return Some(100.0);
    }

    let lower_name: Vec<char> = app.name.to_lowercase().chars().collect();
    if let Some(name_score) = match_target(&lower_name, tokens) {
        if lower_name.as_slice() == lower_query {
            return Some(name_score + 40.0);
        }
        if lower_name.starts_with(lower_query) {
            return Some(name_score + 20.0);
        }
        return Some(name_score);
    }

    let mut best: Option<f64> = None;
    for keyword in &app.keywords {
        let lower_kw: Vec<char> = keyword.to_lowercase().chars().collect();
        if let Some(score) = match_target(&lower_kw, tokens)
            && best.is_none_or(|b| score > b)
        {
            best = Some(score);
        }
    }
    best.map(|best| best - 4.0)
}

fn match_target(lower_target: &[char], tokens: &[Vec<char>]) -> Option<f64> {
    if tokens.len() == 1 {
        return fuzzy_score_core(&tokens[0], lower_target, None);
    }
    let mut total = 0.0;
    for token in tokens {
        total += fuzzy_score_core(token, lower_target, None)?;
    }
    Some(total)
}

fn normalize_text(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect()
}
