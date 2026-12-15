//! Search execution over immutable `Base` slices and live `Delta` overlays.
//!
//! Uses length-bucket skips, character bitmasks, parallel range scans, exact
//! `(score, name)` cutoff pruning, and cycle-bounded posting-list traversal so
//! even corrupted unverified snapshots cannot panic or infinite-loop.

use std::cmp::Ordering;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Instant;

use neo_frizbee::{Config, Matcher, Pattern, PatternConfig, SortStrategy, SIMD_CHUNK_BYTES};
use rayon::prelude::*;

use super::{
    Inner, Segment, VolumeSlot, CANCEL_CHECK_INTERVAL, CLOSE_EDIT_STEP, CLOSE_TYPO_SCORE,
    FLAG_DEAD, FLAG_DIRECTORY, FLAG_EXCLUDED, FLAG_PENALTY_MASK, MAX_SCAN_THREADS,
    MIN_ROWS_PER_THREAD, MIN_TYPO_QUERY_CHARS, NONE, NO_PLACES, PENALTY_STEP, PROBE_TOKENS,
    TYPO_FAR, TYPO_MAX_CHUNKS,
};
use crate::catalog::search::{is_strong_match, name_score, DIRECTORY_BONUS};
use crate::catalog::types::CandidateEntry;

/// What the store found for a query.
#[derive(Default)]
pub struct IndexCandidates {
    pub entries: Vec<CandidateEntry>,
    pub typos: Vec<(CandidateEntry, i32)>,
}

/// A query parsed once per search.
pub struct NameQuery<'a> {
    pub(super) full: &'a str,
    full_chars: usize,
    pub(super) tokens: &'a [&'a str],
    mask: u32,
    long: bool,
    min_name_bytes: usize,
    substring_tokens: Vec<&'a str>,
    probe_tokens: &'a [&'a str],
}

#[derive(Clone, Copy)]
pub(super) struct Hit {
    pub(super) score: i32,
    pub(super) index: u32,
    pub(super) name: u32,
    pub(super) seg: VolumeSlot,
    pub(super) typo: bool,
    pub(super) places: u32,
}

impl<'a> NameQuery<'a> {
    pub fn new(full: &'a str, tokens: &'a [&'a str]) -> Self {
        let full_chars = full.chars().count();
        let long = full_chars >= 3;
        let max_token_bytes = tokens.iter().map(|t| t.len()).max().unwrap_or(0);
        let min_name_bytes = if long { max_token_bytes } else { full.len() };
        Self {
            full,
            full_chars,
            tokens,
            mask: tokens.iter().fold(0, |mask, token| mask | char_mask(token)),
            long,
            min_name_bytes,
            substring_tokens: tokens
                .iter()
                .copied()
                .filter(|token| token.chars().count() >= 3)
                .collect(),
            probe_tokens: &tokens[..tokens.len().min(PROBE_TOKENS)],
        }
    }

    pub(super) fn wants_typos(&self) -> bool {
        self.full.chars().filter(|c| c.is_alphanumeric()).count() >= MIN_TYPO_QUERY_CHARS
    }

    fn token_typos(token: &str) -> u16 {
        match token.chars().count() {
            0..=3 => 0,
            4..=7 => 1,
            _ => 2,
        }
    }

    fn typo_budget(&self) -> u32 {
        self.tokens.iter().map(|token| u32::from(Self::token_typos(token))).sum()
    }

    fn typo_matcher(&self) -> Matcher {
        let patterns = self
            .tokens
            .iter()
            .map(|token| {
                let typos = Self::token_typos(token);
                Pattern::new(token, PatternConfig::default().max_typos(Some(typos)))
            })
            .collect::<Vec<_>>();
        let config = Config { sort: SortStrategy::Unsorted, ..Config::default() };
        Matcher::from_patterns(&patterns, &config)
    }

    pub(in super::super) fn admits(&self, name: &str) -> bool {
        if name.starts_with(self.full) {
            return true;
        }
        if !self.long {
            return false;
        }
        if !self.substring_tokens.is_empty()
            && self.substring_tokens.iter().all(|token| name.contains(token))
        {
            return true;
        }
        self.probe_tokens.iter().any(|token| starts_with_subsequence(name, token))
    }

    #[inline]
    fn base_score(&self, name: &str) -> Option<i32> {
        if self.admits(name) {
            name_score(name, false, self.tokens, self.full)
        } else {
            None
        }
    }
}

fn scan_threads() -> usize {
    rayon::current_num_threads().clamp(1, MAX_SCAN_THREADS)
}

fn starts_with_subsequence(name: &str, token: &str) -> bool {
    let mut wanted = token.chars();
    let Some(first) = wanted.next() else {
        return false;
    };
    let mut name_chars = name.chars();
    if name_chars.next() != Some(first) {
        return false;
    }
    let mut next = wanted.next();
    for character in name_chars {
        match next {
            None => return true,
            Some(expected) if expected == character => next = wanted.next(),
            Some(_) => {}
        }
    }
    next.is_none()
}

impl Segment {
    pub(super) fn candidate(&self, hit: &Hit) -> CandidateEntry {
        let entry = hit.index as usize;
        let is_directory = self.flags_of(entry) & FLAG_DIRECTORY != 0;
        CandidateEntry {
            id: i64::from(self.slot) << 32 | i64::from(hit.index),
            display_path: self.path_of(hit.index),
            lower_name: self.name_str(hit.name as usize).to_string(),
            is_directory,
        }
    }
}

impl Inner {
    pub(super) fn compare(&self, left: &Hit, right: &Hit) -> Ordering {
        self.compare_names(left, right)
            .then_with(|| self.places(left).cmp(&self.places(right)))
            .then_with(|| (left.seg, left.index).cmp(&(right.seg, right.index)))
    }

    fn compare_names(&self, left: &Hit, right: &Hit) -> Ordering {
        right.score.cmp(&left.score).then_with(|| {
            if left.seg == right.seg {
                if left.name == right.name {
                    return Ordering::Equal;
                }
                let seg = self.seg(left.seg);
                let base_n = seg.base.names_ends.len() as u32;
                if left.name < base_n && right.name < base_n {
                    // `Base` names are sorted strictly ascending by `(byte_len, lex)`.
                    return left.name.cmp(&right.name);
                }
                let left_name = seg.name_str(left.name as usize);
                let right_name = seg.name_str(right.name as usize);
                return left_name
                    .len()
                    .cmp(&right_name.len())
                    .then_with(|| left_name.cmp(right_name));
            }
            let left_name = self.seg(left.seg).name_str(left.name as usize);
            let right_name = self.seg(right.seg).name_str(right.name as usize);
            left_name.len().cmp(&right_name.len()).then_with(|| left_name.cmp(right_name))
        })
    }

    fn places(&self, hit: &Hit) -> u32 {
        if hit.places == NO_PLACES {
            self.seg(hit.seg).places_of(hit.index)
        } else {
            hit.places
        }
    }

    fn fill_places(&self, hit: &mut Hit) {
        if hit.places == NO_PLACES {
            hit.places = self.seg(hit.seg).places_of(hit.index);
        }
    }

    fn keep_best(&self, hits: &mut Vec<Hit>, wanted: usize) {
        if hits.len() <= wanted {
            return;
        }
        hits.select_nth_unstable_by(wanted - 1, |a, b| self.compare_names(a, b));
        let edge = hits[wanted - 1];
        let mut tied = 0;
        for hit in hits.iter_mut() {
            if self.compare_names(hit, &edge) == Ordering::Equal {
                self.fill_places(hit);
                tied += 1;
            }
        }
        if tied > 1 {
            hits.select_nth_unstable_by(wanted - 1, |a, b| self.compare(a, b));
        }
        hits.truncate(wanted);
    }

    pub(super) fn rank(&self, hits: &mut Vec<Hit>, wanted: usize) {
        self.keep_best(hits, wanted);
        hits.sort_unstable_by(|a, b| self.compare_names(a, b));
        for index in 1..hits.len() {
            if self.compare_names(&hits[index - 1], &hits[index]) == Ordering::Equal {
                self.fill_places(&mut hits[index - 1]);
                self.fill_places(&mut hits[index]);
            }
        }
        hits.sort_unstable_by(|a, b| self.compare(a, b));
    }

    pub(super) fn top_hits(
        &self,
        query: &NameQuery<'_>,
        wanted: usize,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        let mut hits = Vec::new();
        for segment in self.segments() {
            let base_total = segment.base.names_ends.len();
            let start = (segment.base.len_offsets[query.min_name_bytes.min(256)] as usize).min(base_total);
            let span = base_total.saturating_sub(start);
            let shared_floor = AtomicU64::new(pack_floor(i32::MIN, u32::MAX));
            let threads = scan_threads()
                .min(span.div_ceil(MIN_ROWS_PER_THREAD))
                .max(1);
            let mut found = if span == 0 {
                Vec::new()
            } else if threads == 1 {
                self.scan_base(segment, start..base_total, query, wanted, &shared_floor, is_cancelled)
            } else {
                let chunk = span.div_ceil(threads).max(1);
                (0..threads)
                    .into_par_iter()
                    .flat_map_iter(|worker| {
                        let lo = start + worker * chunk;
                        let hi = (lo + chunk).min(base_total);
                        if lo < hi {
                            self.scan_base(segment, lo..hi, query, wanted, &shared_floor, is_cancelled)
                        } else {
                            Vec::new()
                        }
                    })
                    .collect()
            };
            if !segment.delta.names_ends.is_empty() && !is_cancelled() {
                found.extend(self.scan_delta(segment, query, wanted, is_cancelled));
            }
            self.keep_best(&mut found, wanted);
            hits.extend(found);
        }
        self.rank(&mut hits, wanted);
        hits
    }

    /// Scans sorted immutable base slices with exact `(score, name)` cutoff
    /// pruning shared across workers.
    fn scan_base(
        &self,
        segment: &Segment,
        range: std::ops::Range<usize>,
        query: &NameQuery<'_>,
        wanted: usize,
        shared_floor: &AtomicU64,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        let masks = segment.base.names_masks.as_slice();
        let ends = segment.base.names_ends.as_slice();
        let names_text = &segment.base.names_text;
        let query_mask = query.mask;

        let mut hits = Vec::new();
        let mut floor_score = i32::MIN;
        let mut floor_name = u32::MAX;
        let mut hidden = 0usize;
        let mut cursor = range.start;

        while cursor < range.end {
            if is_cancelled() {
                return Vec::new();
            }
            let block_end = range.end.min(cursor + CANCEL_CHECK_INTERVAL);
            let mut i = cursor;
            while i < block_end {
                let chunk_end = (i + 16).min(block_end);
                if chunk_end - i == 16 {
                    let mut any = false;
                    for &m in &masks[i..i + 16] {
                        any |= m & query_mask == query_mask;
                    }
                    if !any {
                        i = chunk_end;
                        continue;
                    }
                }
                let global = shared_floor.load(AtomicOrdering::Relaxed);
                if global != 0 {
                    let (gs, gn) = unpack_floor(global);
                    if gs > floor_score || (gs == floor_score && gn < floor_name) {
                        floor_score = gs;
                        floor_name = gn;
                    }
                }
                for name in i..chunk_end {
                    if masks[name] & query_mask != query_mask {
                        continue;
                    }
                    let start = if name == 0 { 0 } else { ends[name - 1] as usize };
                    let text = names_text.slice(start, ends[name] as usize);
                    let Some(base_score) = query.base_score(text) else {
                        continue;
                    };
                    let name_u32 = name as u32;
                    if pruned_by_floor(base_score + DIRECTORY_BONUS, name_u32, floor_score, floor_name) {
                        continue;
                    }
                    self.expand_base_name(
                        segment,
                        name,
                        base_score,
                        wanted,
                        &mut hits,
                        &mut floor_score,
                        &mut floor_name,
                        shared_floor,
                        &mut hidden,
                    );
                }
                i = chunk_end;
            }
            cursor = block_end;
        }

        if hidden > 0 {
            segment.hidden_seen.fetch_add(hidden, AtomicOrdering::Relaxed);
        }
        hits
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_base_name(
        &self,
        segment: &Segment,
        name: usize,
        base_score: i32,
        wanted: usize,
        hits: &mut Vec<Hit>,
        floor_score: &mut i32,
        floor_name: &mut u32,
        shared_floor: &AtomicU64,
        hidden: &mut usize,
    ) {
        let name_u32 = name as u32;
        let total_entries = segment.entries();
        let mut entry = segment.name_head(name);
        let mut steps = 0usize;
        while entry != NONE && steps < total_entries {
            steps += 1;
            let current = entry as usize;
            if current >= total_entries {
                break;
            }
            entry = segment.next_of(current);
            let flags = segment.flags_of(current);
            if flags & (FLAG_DEAD | FLAG_EXCLUDED) != 0 {
                continue;
            }
            let dir_bonus = if flags & FLAG_DIRECTORY != 0 { DIRECTORY_BONUS } else { 0 };
            let score = base_score + dir_bonus - i32::from(flags & FLAG_PENALTY_MASK) * PENALTY_STEP;
            if pruned_by_floor(score, name_u32, *floor_score, *floor_name) {
                continue;
            }
            if !segment.parent_alive(current) {
                *hidden += 1;
                continue;
            }
            hits.push(Hit {
                score,
                index: current as u32,
                name: name_u32,
                seg: segment.slot,
                typo: false,
                places: NO_PLACES,
            });
            if hits.len() >= wanted * 2 {
                self.tighten_base_floor(hits, wanted, floor_score, floor_name, shared_floor);
            }
        }
        if *floor_score == i32::MIN && hits.len() >= wanted {
            self.tighten_base_floor(hits, wanted, floor_score, floor_name, shared_floor);
        }
    }

    fn tighten_base_floor(
        &self,
        hits: &mut Vec<Hit>,
        wanted: usize,
        floor_score: &mut i32,
        floor_name: &mut u32,
        shared_floor: &AtomicU64,
    ) {
        if hits.len() < wanted {
            return;
        }
        if hits.len() > wanted {
            self.keep_best(hits, wanted);
        } else {
            hits.select_nth_unstable_by(wanted - 1, |a, b| self.compare_names(a, b));
        }
        let edge = hits[wanted - 1];
        let packed = pack_floor(edge.score, edge.name);
        let prev = shared_floor.fetch_max(packed, AtomicOrdering::Relaxed);
        let (fs, fnm) = unpack_floor(prev.max(packed));
        *floor_score = fs;
        *floor_name = fnm;
    }

    /// Scans the small delta name pool added by live USN journal events.
    fn scan_delta(
        &self,
        segment: &Segment,
        query: &NameQuery<'_>,
        wanted: usize,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        let base_names = segment.base.names_ends.len();
        let mut hits = Vec::new();
        let mut floor = i32::MIN;
        let mut hidden = 0usize;
        for local in 0..segment.delta.names_ends.len() {
            if local % CANCEL_CHECK_INTERVAL == 0 && is_cancelled() {
                return Vec::new();
            }
            if segment.delta.names_masks[local] & query.mask != query.mask {
                continue;
            }
            let text = segment.delta.name_str(local);
            let Some(base_score) = query.base_score(text) else {
                continue;
            };
            self.expand_delta_name(
                segment,
                base_names + local,
                base_score,
                wanted,
                &mut hits,
                &mut floor,
                &mut hidden,
            );
        }
        if hidden > 0 {
            segment.hidden_seen.fetch_add(hidden, AtomicOrdering::Relaxed);
        }
        hits
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_delta_name(
        &self,
        segment: &Segment,
        name: usize,
        base_score: i32,
        wanted: usize,
        hits: &mut Vec<Hit>,
        floor: &mut i32,
        hidden: &mut usize,
    ) {
        let total_entries = segment.entries();
        let mut entry = segment.name_head(name);
        let mut steps = 0usize;
        while entry != NONE && steps < total_entries {
            steps += 1;
            let current = entry as usize;
            if current >= total_entries {
                break;
            }
            entry = segment.next_of(current);
            let flags = segment.flags_of(current);
            if flags & (FLAG_DEAD | FLAG_EXCLUDED) != 0 {
                continue;
            }
            let dir_bonus = if flags & FLAG_DIRECTORY != 0 { DIRECTORY_BONUS } else { 0 };
            let score = base_score + dir_bonus - i32::from(flags & FLAG_PENALTY_MASK) * PENALTY_STEP;
            if score < *floor {
                continue;
            }
            if !segment.parent_alive(current) {
                *hidden += 1;
                continue;
            }
            hits.push(Hit {
                score,
                index: current as u32,
                name: name as u32,
                seg: segment.slot,
                typo: false,
                places: NO_PLACES,
            });
            if hits.len() >= wanted * 8 {
                self.keep_best(hits, wanted);
                *floor = hits.iter().map(|hit| hit.score).min().unwrap_or(i32::MIN);
            }
        }
    }

    pub(super) fn has_strong_hit(&self, hits: &[Hit], query: &NameQuery<'_>) -> bool {
        hits.iter().any(|hit| {
            let segment = self.seg(hit.seg);
            let directory = segment.flags_of(hit.index as usize) & FLAG_DIRECTORY != 0;
            is_strong_match(
                segment.name_str(hit.name as usize),
                directory,
                query.tokens,
                query.full,
            )
        })
    }

    pub(super) fn close_name_rank(
        &self,
        segment: &Segment,
        name: usize,
        closeness: &mut Closeness,
    ) -> Option<i32> {
        let text = segment.name_str(name);
        let distance = closeness.distance(text)?;
        Some(closeness.base + (TYPO_FAR - distance) as i32 * CLOSE_EDIT_STEP - text.len().min(80) as i32)
    }

    pub(super) fn close_entry_rank(&self, name_rank: i32, segment: &Segment, entry: usize) -> i32 {
        let flags = segment.flags_of(entry);
        let directory_bonus = if flags & FLAG_DIRECTORY != 0 { DIRECTORY_BONUS } else { 0 };
        let penalty = i32::from(flags & FLAG_PENALTY_MASK) * PENALTY_STEP;
        name_rank + directory_bonus - penalty
    }

    pub(super) fn typo_hits(
        &self,
        query: &NameQuery<'_>,
        wanted: usize,
        admitted: &[Hit],
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        let mut hits = Vec::new();
        for segment in self.segments() {
            if is_cancelled() {
                return Vec::new();
            }
            hits.extend(self.typo_hits_in(segment, query, wanted, admitted, is_cancelled));
        }
        self.rank(&mut hits, wanted);
        hits
    }

    fn typo_hits_in(
        &self,
        segment: &Segment,
        query: &NameQuery<'_>,
        wanted: usize,
        admitted: &[Hit],
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        let mut admitted_ids = admitted
            .iter()
            .filter(|hit| hit.seg == segment.slot)
            .map(|hit| hit.index)
            .collect::<Vec<_>>();
        admitted_ids.sort_unstable();
        let mut hits = Vec::new();
        let min_typo_bytes = query.full_chars.saturating_sub(1);
        let base_total = segment.base.names_ends.len();
        let base_start = (segment.base.len_offsets[min_typo_bytes.min(256)] as usize).min(base_total);
        self.typo_hits_in_pool(
            segment,
            segment.base.names_text.as_bytes(),
            segment.base.names_ends.as_slice(),
            segment.base.names_masks.as_slice(),
            base_start..base_total,
            0,
            query,
            wanted,
            &admitted_ids,
            is_cancelled,
            &mut hits,
        );
        if !segment.delta.names_ends.is_empty() && !is_cancelled() {
            self.typo_hits_in_pool(
                segment,
                segment.delta.names_text.as_bytes(),
                &segment.delta.names_ends,
                &segment.delta.names_masks,
                0..segment.delta.names_ends.len(),
                base_total,
                query,
                wanted,
                &admitted_ids,
                is_cancelled,
                &mut hits,
            );
        }
        self.rank(&mut hits, wanted);
        hits
    }

    #[allow(clippy::too_many_arguments)]
    fn typo_hits_in_pool(
        &self,
        segment: &Segment,
        text: &[u8],
        ends: &[u32],
        masks: &[u32],
        range: std::ops::Range<usize>,
        name_offset: usize,
        query: &NameQuery<'_>,
        wanted: usize,
        admitted: &[u32],
        is_cancelled: &(dyn Fn() -> bool + Sync),
        hits: &mut Vec<Hit>,
    ) {
        let span = range.end.saturating_sub(range.start);
        if span == 0 || is_cancelled() {
            return;
        }
        const MAX_TYPO_BYTES: usize = TYPO_MAX_CHUNKS * SIMD_CHUNK_BYTES;
        let min_typo_bytes = query.full_chars.saturating_sub(1).max(1);
        let budget = query.typo_budget();

        let started = Instant::now();
        let threads = if span < 4_096 {
            1
        } else {
            scan_threads().min(span.div_ceil(32_768)).max(1)
        };
        let chunk = span.div_ceil(threads).max(1);

        let filter_worker = |worker: usize| -> Vec<(u32, usize)> {
            let lo = range.start + worker * chunk;
            let hi = (lo + chunk).min(range.end);
            if lo >= hi || is_cancelled() {
                return Vec::new();
            }
            let mut closeness = Closeness::new(query);
            let mut found = Vec::new();
            for idx in lo..hi {
                if (idx - lo).is_multiple_of(CANCEL_CHECK_INTERVAL) && is_cancelled() {
                    return Vec::new();
                }
                if (query.mask & !masks[idx]).count_ones() > budget {
                    continue;
                }
                let start = if idx == 0 { 0 } else { ends[idx - 1] as usize };
                let end = ends[idx] as usize;
                let length = end.saturating_sub(start);
                if length < min_typo_bytes || length > MAX_TYPO_BYTES {
                    continue;
                }
                let Some(name_str) = text.get(start..end).and_then(|s| std::str::from_utf8(s).ok())
                else {
                    continue;
                };
                if let Some(dist) = closeness.distance(name_str) {
                    found.push((idx as u32, dist));
                }
            }
            found
        };

        let surviving: Vec<(u32, usize)> = if threads == 1 {
            filter_worker(0)
        } else {
            (0..threads).into_par_iter().flat_map_iter(filter_worker).collect()
        };
        if is_cancelled() || surviving.is_empty() {
            return;
        }

        let mut packed_text = Vec::new();
        let mut spans: Vec<(usize, usize)> = Vec::with_capacity(surviving.len());
        for &(local, _) in &surviving {
            let idx = local as usize;
            let start = if idx == 0 { 0 } else { ends[idx - 1] as usize };
            let end = ends[idx] as usize;
            let off = packed_text.len();
            if let Some(slice) = text.get(start..end) {
                packed_text.extend_from_slice(slice);
                spans.push((off, slice.len()));
            } else {
                spans.push((off, 0));
            }
        }
        packed_text.resize(packed_text.len() + SIMD_CHUNK_BYTES, 0);

        let resolve = |pos: u32, chunks: &mut [*const u8; TYPO_MAX_CHUNKS]| {
            let (off, length) = spans[pos as usize];
            let count = length.div_ceil(SIMD_CHUNK_BYTES);
            if count == 0 || count > TYPO_MAX_CHUNKS {
                return None;
            }
            let base = packed_text[off..].as_ptr();
            for (chunk_idx, pointer) in chunks.iter_mut().take(count).enumerate() {
                *pointer = base.wrapping_add(chunk_idx * SIMD_CHUNK_BYTES);
            }
            Some((count, length as u16))
        };
        let mut matches = query
            .typo_matcher()
            .match_range_parallel_resolved(surviving.len(), &resolve, 1);
        let matched = started.elapsed();
        let match_count = matches.len();
        matches.sort_unstable_by(|a, b| {
            let (la, da) = surviving[a.index as usize];
            let (lb, db) = surviving[b.index as usize];
            da.cmp(&db).then_with(|| la.cmp(&lb))
        });

        let close_base = CLOSE_TYPO_SCORE * query.tokens.len() as i32;
        let total_entries = segment.entries();
        let is_base_pool = name_offset == 0;
        let mut floor_score = i32::MIN;
        let mut floor_name = u32::MAX;

        for found in matches {
            let (local, distance) = surviving[found.index as usize];
            let name = name_offset + local as usize;
            let text_len = spans[found.index as usize].1;
            let name_rank =
                close_base + (TYPO_FAR - distance) as i32 * CLOSE_EDIT_STEP - text_len.min(80) as i32;
            let max_score = name_rank + DIRECTORY_BONUS;
            if (is_base_pool && pruned_by_floor(max_score, local, floor_score, floor_name))
                || (!is_base_pool && max_score < floor_score)
            {
                continue;
            }
            let mut entry = segment.name_head(name);
            let mut steps = 0usize;
            while entry != NONE && steps < total_entries {
                steps += 1;
                let current = entry as usize;
                if current >= total_entries {
                    break;
                }
                entry = segment.next_of(current);
                let flags = segment.flags_of(current);
                if flags & (FLAG_DEAD | FLAG_EXCLUDED) != 0 {
                    continue;
                }
                let score = self.close_entry_rank(name_rank, segment, current);
                if (is_base_pool && pruned_by_floor(score, local, floor_score, floor_name))
                    || (!is_base_pool && score < floor_score)
                {
                    continue;
                }
                if admitted.binary_search(&(current as u32)).is_ok()
                    || !segment.parent_alive(current)
                {
                    continue;
                }
                hits.push(Hit {
                    score,
                    index: current as u32,
                    name: name as u32,
                    seg: segment.slot,
                    typo: true,
                    places: NO_PLACES,
                });
                if hits.len() >= wanted * 2 {
                    self.keep_best(hits, wanted);
                    let edge = hits[wanted - 1];
                    floor_score = edge.score;
                    floor_name = edge.name;
                }
            }
            if floor_score == i32::MIN && hits.len() >= wanted {
                if hits.len() > wanted {
                    self.keep_best(hits, wanted);
                } else {
                    hits.select_nth_unstable_by(wanted - 1, |a, b| self.compare_names(a, b));
                }
                let edge = hits[wanted - 1];
                floor_score = edge.score;
                floor_name = edge.name;
            }
        }
        if crate::catalog::catalog_debug_enabled() {
            eprintln!(
                "[catalog] typo pass matches={match_count} match_ms={} rank_ms={}",
                matched.as_millis(),
                (started.elapsed() - matched).as_millis()
            );
        }
    }
}

#[inline]
fn pack_floor(score: i32, name: u32) -> u64 {
    let s = (score as u32) ^ 0x8000_0000;
    let n = !name;
    (u64::from(s) << 32) | u64::from(n)
}

#[inline]
fn unpack_floor(packed: u64) -> (i32, u32) {
    let s = ((packed >> 32) as u32 ^ 0x8000_0000) as i32;
    let n = !(packed as u32);
    (s, n)
}

/// Exact 2-tuple cutoff for sorted `Base` names: returns `true` iff `(score, name)`
/// strictly loses under `compare_names` to every hit in the current top-`wanted` set.
#[inline]
fn pruned_by_floor(score: i32, name: u32, floor_score: i32, floor_name: u32) -> bool {
    score < floor_score || (score == floor_score && name > floor_name)
}

pub(super) struct Closeness {
    query: Vec<char>,
    base: i32,
    edits: usize,
    name: Vec<char>,
    cells: Vec<usize>,
}

impl Closeness {
    pub(super) fn new(query: &NameQuery<'_>) -> Self {
        Self {
            query: query.full.chars().collect(),
            base: CLOSE_TYPO_SCORE * query.tokens.len() as i32,
            edits: if query.full.chars().count() >= 8 { 2 } else { 1 },
            name: Vec::new(),
            cells: Vec::new(),
        }
    }

    fn distance(&mut self, name: &str) -> Option<usize> {
        let mut start = name.chars();
        let (first, second) = (start.next()?, start.next());
        let query = &self.query;
        let plausible = Some(&first) == query.first()
            || Some(&first) == query.get(1)
            || second.as_ref() == query.first();
        if !plausible {
            return None;
        }
        let distance = prefix_distance(query, name, &mut self.name, &mut self.cells);
        (distance <= self.edits).then_some(distance)
    }
}

fn prefix_distance(
    query: &[char],
    name: &str,
    name_chars: &mut Vec<char>,
    cells: &mut Vec<usize>,
) -> usize {
    name_chars.clear();
    name_chars.extend(name.chars().take(query.len() + 1));
    let name = &name_chars[..];
    let width = name.len() + 1;
    cells.clear();
    cells.resize((query.len() + 1) * width, 0);
    for (column, cell) in cells.iter_mut().take(width).enumerate() {
        *cell = column;
    }
    for row in 1..=query.len() {
        let wanted = query[row - 1];
        cells[row * width] = row;
        for column in 1..width {
            let cell = row * width + column;
            let found = name[column - 1];
            let mut best = (cells[cell - width - 1] + usize::from(wanted != found))
                .min(cells[cell - width] + 1)
                .min(cells[cell - 1] + 1);
            if row > 1 && column > 1 && wanted == name[column - 2] && query[row - 2] == found {
                best = best.min(cells[cell - 2 * width - 2] + 1);
            }
            cells[cell] = best;
        }
    }
    let last = query.len() * width;
    (query.len().saturating_sub(1)..=query.len() + 1)
        .filter(|&column| column < width)
        .map(|column| cells[last + column])
        .min()
        .unwrap_or(TYPO_FAR)
        .min(TYPO_FAR)
}

pub(super) fn char_mask(text: &str) -> u32 {
    text.bytes().fold(0, |mask, byte| {
        mask | match byte {
            b'a'..=b'z' => 1 << (byte - b'a'),
            b'0'..=b'9' => 1 << 26,
            b'.' => 1 << 27,
            b'_' | b'-' | b' ' => 1 << 28,
            0x80..=0xff => 1 << 29,
            _ => 1 << 30,
        }
    })
}
