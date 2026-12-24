//! Search over the names of the store.
//!
//! A search is some ten microseconds of work, so it starts no other thread.
//! It reads few names, and only for scores that can still enter the result:
//!
//! 1. The names that start with the query are neighbors in each length bucket:
//!    a binary search finds them.
//! 2. The names that contain it, and those that only have its letters in order,
//!    come from the bit rows of the [`NameFilter`].
//! 3. When no name is a strong match, the names that start with the query but
//!    for a typing error.
//!
//! Each step goes from short names to long ones and stops at the first length
//! whose best possible score is below the rows it has: the result is exact.
//! Every loop is bounded, so a damaged snapshot gives wrong rows at worst.

use std::cmp::Ordering;
use std::ops::Range;
use std::sync::atomic::Ordering as AtomicOrdering;

pub(super) use super::filter::char_mask;
use super::filter::{letters_in, letters_more_than, Candidates};
use super::{
    FileStore, Inner, Segment, VolumeSlot, CLOSE_EDIT_STEP, CLOSE_TYPO_SCORE, FLAG_DEAD, FLAG_DIRECTORY,
    FLAG_EXCLUDED, FLAG_PENALTY_MASK, LEN_BUCKETS, MAX_TYPO_HITS, MIN_TYPO_QUERY_CHARS, NO_PLACES,
    PENALTY_STEP, PROBE_TOKENS, TYPO_FAR,
};
use crate::catalog::search::{
    find_bytes, inside_score, is_strong_match, is_word_start, length_cost, name_score, scattered_score, scattered_score_bound,
    BEST_WORD_SCORE, DIRECTORY_BONUS, EXACT_SCORE, EXTENSION_WORD_SCORE, INSIDE_SCORE_BOUND, MAX_INSERTED_BYTES, NEAR_EXACT_SCORE,
    START_SCORE, STEM_SCORE, WORD_START_BONUS,
};
use crate::catalog::types::CandidateEntry;

/// Names between two checks for a newer search.
const CANCEL_CHECK_NAMES: usize = 1 << 16;
/// The weak rows that are compared with the query for a typing error.
const MIN_WEAK_ROWS: usize = 150;

/// What the store found for a query, best first.
#[derive(Default)]
pub struct IndexCandidates {
    pub entries: Vec<CandidateEntry>,
    pub typos: Vec<(CandidateEntry, i32)>,
}

// --- shims: the accessors of the new index layout, on the present one ---
pub static READS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub static BLOCKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub static LOOKUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub static ENTRIES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(super) struct NameReader<'s>(&'s Segment, usize);

impl NameReader<'_> {
    #[inline]
    pub(super) fn text(&mut self, name: usize) -> &str {
        READS.fetch_add(1, AtomicOrdering::Relaxed);
        if name / 16 != self.1 {
            self.1 = name / 16;
            BLOCKS.fetch_add(1, AtomicOrdering::Relaxed);
        }
        self.0.name_str(name)
    }
}

impl NameReader<'_> {
    /// The bytes that `name` shares with the name before it (0 when unknown).
    pub(super) fn shared(&self, name: usize) -> usize {
        if name % 16 == 0 {
            return 0;
        }
        let (a, b) = (self.0.name_str(name - 1).as_bytes(), self.0.name_str(name).as_bytes());
        a.iter().zip(b).take_while(|(a, b)| a == b).count()
    }
}

impl Segment {
    pub(super) fn names(&self) -> NameReader<'_> {
        NameReader(self, usize::MAX)
    }

    pub(super) fn base_names(&self) -> usize {
        self.base_ref().names_ends.len()
    }

    pub(super) fn base_names_of_len(&self, len: usize) -> Range<usize> {
        let base = self.base_ref();
        let total = self.base_names();
        let from = (base.len_offsets[len.min(256)] as usize).min(total);
        let to = if len < 256 { (base.len_offsets[len + 1] as usize).min(total) } else { total };
        from..to.max(from)
    }

    pub(super) fn first_base_name_from(&self, within: Range<usize>, key: &str) -> usize {
        LOOKUPS.fetch_add(1, AtomicOrdering::Relaxed);
        let (mut lo, mut hi) = (within.start, within.end);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.base_ref().name_str(mid) < key { lo = mid + 1 } else { hi = mid }
        }
        lo
    }

    pub(super) fn entries_of(&self, name: usize) -> impl Iterator<Item = u32> + '_ {
        let total = self.entries();
        let mut entry = self.name_head(name);
        (0..total).map_while(move |_| {
            let current = entry;
            if current as usize >= total {
                return None;
            }
            ENTRIES.fetch_add(1, AtomicOrdering::Relaxed);
            entry = self.next_of(current as usize);
            Some(current)
        })
    }
}
// --- end of the shims ---

/// A query parsed once per search.
pub struct NameQuery<'a> {
    pub(super) full: &'a str,
    full_chars: usize,
    pub(super) tokens: &'a [&'a str],
    /// For the names that the journal added, and for the filter.
    kinds: u32,
    letters: u64,
    /// At least three characters: shorter queries find only names that start
    /// with them.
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
        Self {
            full,
            full_chars,
            tokens,
            kinds: tokens.iter().fold(0, |kinds, token| kinds | char_mask(token)),
            letters: tokens.iter().fold(0, |letters, token| letters | letters_in(token)),
            long,
            min_name_bytes: if long { max_token_bytes } else { full.len() },
            substring_tokens: tokens
                .iter()
                .copied()
                .filter(|token| token.chars().count() >= 3)
                .collect(),
            probe_tokens: &tokens[..tokens.len().min(PROBE_TOKENS)],
        }
    }

    fn wants_typos(&self) -> bool {
        self.full.chars().filter(|c| c.is_alphanumeric()).count() >= MIN_TYPO_QUERY_CHARS
    }

    pub(in super::super) fn admits(&self, name: &str) -> bool {
        name.starts_with(self.full) || (self.long && (self.is_in(name) || self.is_scattered_in(name)))
    }

    /// Every word of three characters or more is in `name`.
    fn is_in(&self, name: &str) -> bool {
        !self.substring_tokens.is_empty()
            && self.substring_tokens.iter().all(|token| find_bytes(name.as_bytes(), token.as_bytes()).is_some())
    }

    /// `name` starts with the first letter of a word and has its other letters
    /// in order.
    fn is_scattered_in(&self, name: &str) -> bool {
        self.probe_tokens.iter().any(|token| starts_with_subsequence(name, token))
    }

    fn base_score(&self, name: &str) -> Option<i32> {
        if self.admits(name) { name_score(name, false, self.tokens, self.full) } else { None }
    }

    fn words(&self) -> i32 {
        self.tokens.len() as i32
    }
}

fn starts_with_subsequence(name: &str, token: &str) -> bool {
    if token.is_ascii() {
        // The bytes of a letter outside ASCII are none of these.
        return in_order(token.bytes(), name.bytes());
    }
    in_order(token.chars(), name.chars())
}

/// `wanted` starts `letters`, and its rest follows in order.
fn in_order<T: PartialEq>(mut wanted: impl Iterator<Item = T>, mut letters: impl Iterator<Item = T>) -> bool {
    match (wanted.next(), letters.next()) {
        (Some(first), Some(letter)) if first == letter => wanted.all(|next| letters.any(|letter| letter == next)),
        _ => false,
    }
}

/// What the flags of an entry add to the score of its name.
fn entry_score(flags: u16) -> i32 {
    let bonus = if flags & FLAG_DIRECTORY != 0 { DIRECTORY_BONUS } else { 0 };
    bonus - i32::from(flags & FLAG_PENALTY_MASK) * PENALTY_STEP
}

/// The best rows of one segment so far.
struct Best<'s> {
    inner: &'s Inner,
    segment: &'s Segment,
    is_cancelled: &'s (dyn Fn() -> bool + Sync),
    wanted: usize,
    hits: Vec<Hit>,
    /// A row must have at least this score, and on a tie a name up to
    /// `floor_name`, to be one of the best `wanted`.
    floor_score: i32,
    floor_name: u32,
    /// Look at the folders of each row at once (see [`Best::of`]).
    check_folders: bool,
}

/// Rows more than `wanted` before the worst ones are dropped.
const SPARE_HITS: usize = 16;

impl<'s> Best<'s> {
    /// The best `wanted` rows that `find` adds.
    ///
    /// A row counts only while all its folders are there. That is the case for
    /// almost every row and slow to see, so it is checked for the best rows at
    /// the end. When one is gone, it kept out others: then `find` runs again
    /// and checks each row before it counts.
    fn of(
        inner: &'s Inner,
        segment: &'s Segment,
        wanted: usize,
        is_cancelled: &'s (dyn Fn() -> bool + Sync),
        find: impl Fn(&mut Self),
    ) -> Vec<Hit> {
        let mut best = Self::new(inner, segment, wanted, is_cancelled);
        find(&mut best);
        inner.keep_best(&mut best.hits, wanted);
        let found = best.hits.len();
        best.hits.retain(|hit| segment.parent_alive(hit.index as usize));
        let hidden = found - best.hits.len();
        if hidden > 0 {
            segment.hidden_seen.fetch_add(hidden, AtomicOrdering::Relaxed);
            if found == wanted {
                best = Self::new(inner, segment, wanted, is_cancelled);
                best.check_folders = true;
                find(&mut best);
            }
        }
        best.hits
    }

    fn new(inner: &'s Inner, segment: &'s Segment, wanted: usize, is_cancelled: &'s (dyn Fn() -> bool + Sync)) -> Self {
        Self {
            inner,
            segment,
            is_cancelled,
            wanted,
            hits: Vec::new(),
            floor_score: i32::MIN,
            floor_name: u32::MAX,
            check_folders: false,
        }
    }

    /// A row of `name` with `score` can be one of the best. The ids of the base
    /// names have the order of a tie: shorter first, then alphabetical.
    #[inline]
    fn takes(&self, score: i32, name: usize) -> bool {
        score > self.floor_score || (score == self.floor_score && name as u32 <= self.floor_name)
    }

    /// Adds the entries of `name`. `known`: sorted entries that are rows already.
    fn add(&mut self, name: usize, name_score: i32, typo: bool, known: &[u32]) {
        if !self.takes(name_score + DIRECTORY_BONUS, name) {
            return;
        }
        for entry in self.segment.entries_of(name) {
            let flags = self.segment.flags_of(entry as usize);
            let score = name_score + entry_score(flags);
            if flags & (FLAG_DEAD | FLAG_EXCLUDED) != 0
                || !self.takes(score, name)
                || known.binary_search(&entry).is_ok()
                || (self.check_folders && !self.segment.parent_alive(entry as usize))
            {
                continue;
            }
            let (name, seg) = (name as u32, self.segment.slot);
            self.hits.push(Hit { score, index: entry, name, seg, typo, places: NO_PLACES });
            if self.hits.len() >= self.wanted + SPARE_HITS {
                self.tighten();
            }
        }
        if self.floor_score == i32::MIN && self.hits.len() >= self.wanted {
            self.tighten();
        }
    }

    fn tighten(&mut self) {
        self.inner.keep_best(&mut self.hits, self.wanted);
        let compare = |a: &Hit, b: &Hit| self.inner.compare_names(a, b);
        if let Some(edge) = self.hits.iter().copied().max_by(compare) {
            self.floor_score = edge.score;
            // The names of the journal's changes have no order.
            self.floor_name = if (edge.name as usize) < self.segment.base_names() { edge.name } else { u32::MAX };
        }
    }

    /// The names that start with the query.
    fn find_starts(&mut self, query: &NameQuery<'_>) {
        let mut names = self.segment.names();
        let all = Candidates::all(self.segment.name_filter());
        let starts = all.clone().starting(query.full);
        // A name that is the query and an extension scores far above the other
        // names that start with it, also a long one.
        let stem = format!("{}.", query.full);
        let stems = all.starting(&stem);
        for len in query.full.len()..LEN_BUCKETS - 1 {
            let bucket = self.segment.base_names_of_len(len);
            let bound = match len - query.full.len() {
                0 => EXACT_SCORE,
                1..=MAX_INSERTED_BYTES => NEAR_EXACT_SCORE.max(query.words() * BEST_WORD_SCORE),
                _ if query.words() == 1 => START_SCORE,
                _ => query.words() * BEST_WORD_SCORE,
            };
            let bucket = starts.within(len, bucket);
            let rest = self.add_starting(&mut names, bucket, query, query.full, bound - length_cost(len), &starts);
            self.add_starting(&mut names, rest, query, &stem, STEM_SCORE, &stems);
        }
    }

    /// Adds the names of `range` that start with `key` while `bound` can enter
    /// the result, and returns the names that it did not get to.
    fn add_starting(
        &mut self,
        names: &mut NameReader<'_>,
        range: Range<usize>,
        query: &NameQuery<'_>,
        key: &str,
        bound: i32,
        rows: &Candidates<'_>,
    ) -> Range<usize> {
        if range.is_empty() || !self.takes(bound + DIRECTORY_BONUS, range.start) {
            return range;
        }
        // The names are neighbors: the first is in one of the first blocks.
        let mut left = range.clone();
        let mut name = loop {
            let Some(block) = rows.first_block(left.clone()) else {
                return range.end..range.end;
            };
            let name = self.segment.first_base_name_from(block.clone(), key);
            if name < block.end && names.text(name).starts_with(key) {
                break name;
            }
            left.start = block.end;
        };
        while name < range.end && self.takes(bound + DIRECTORY_BONUS, name) {
            let text = names.text(name);
            if !text.starts_with(key) {
                return range.end..range.end;
            }
            if let Some(score) = name_score(text, false, query.tokens, query.full) {
                self.add(name, score, false, &[]);
            }
            name += 1;
        }
        name..range.end
    }

    /// Reads the candidates of one length while `bound` can enter the result.
    fn scan(
        &mut self,
        names: &mut NameReader<'_>,
        len: usize,
        rows: &Candidates<'_>,
        bound: i32,
        mut score: impl FnMut(&str) -> Result<i32, usize>,
    ) {
        let segment = self.segment;
        let bucket = segment.base_names_of_len(len);
        let bound = bound + DIRECTORY_BONUS;
        if bucket.is_empty() || !self.takes(bound, bucket.start) || (self.is_cancelled)() {
            return;
        }
        let mut failed = Failed::default();
        rows.each(rows.within(len, bucket), |name| {
            if !self.takes(bound, name) {
                return false;
            }
            if failed.covers(name, names) {
                return true;
            }
            match score(names.text(name)) {
                Ok(score) => self.add(name, score, false, &[]),
                Err(bytes) => failed = Failed { name, bytes },
            }
            true
        });
    }

    /// The other names that contain the words of the query. When it has only
    /// words of one or two letters, the names that start with one of these
    /// letters and have the others in order.
    fn find_inside(&mut self, query: &NameQuery<'_>) {
        let mut names = self.segment.names();
        let words = query.words();
        let all = Candidates::all(self.segment.name_filter()).with_letters(query.letters);
        let inside = query.substring_tokens.iter().fold(all, |rows, token| rows.containing(token));
        // Short words only: the names that start with their letters.
        let anchors = query.substring_tokens.is_empty().then(|| first_letters(query.probe_tokens));
        let anchored = |rows: &Candidates<'_>, visit: &mut dyn FnMut(&Candidates<'_>, &str)| match &anchors {
            None => visit(rows, ""),
            Some(letters) => letters.iter().for_each(|letter| visit(&rows.clone().starting(letter), letter)),
        };
        // `first` is not empty for short words.
        let new = |text: &str, first: &str| {
            !text.starts_with(query.full)
                && if first.is_empty() { query.is_in(text) } else { text.starts_with(first) && query.is_scattered_in(text) }
        };
        let rank = |text: &str| name_score(text, false, query.tokens, query.full);
        let lens = || query.min_name_bytes..LEN_BUCKETS - 1;
        let near = |len: usize, bound: i32| {
            let is_near = (1..=MAX_INSERTED_BYTES).contains(&len.wrapping_sub(query.full.len()));
            (if is_near { bound.max(NEAR_EXACT_SCORE) } else { bound }) - length_cost(len)
        };
        if words == 1 {
            // At the start of a word first, then inside one.
            let word_starts = inside.clone().with_word(query.full);
            let rows = inside;
            for (rows, bound, at_word_start) in
                [(word_starts, INSIDE_SCORE_BOUND, true), (rows, INSIDE_SCORE_BOUND - WORD_START_BONUS, false)]
            {
                for len in lens() {
                    let is_near = len <= query.full.len() + MAX_INSERTED_BYTES;
                    self.scan(&mut names, len, &rows, near(len, bound), |text| {
                        let at = find_bytes(text.as_bytes(), query.full.as_bytes()).filter(|&at| at > 0).ok_or(ALONE)?;
                        if is_word_start(text, at) != at_word_start {
                            return Err(ALONE);
                        }
                        if is_near { rank(text).ok_or(ALONE) } else { Ok(inside_score(text, at) - length_cost(len)) }
                    });
                }
            }
            return;
        }
        // The highest scores of several words come from a word that is the
        // extension, then from one at the start.
        let mut tokens = query.tokens.to_vec();
        tokens.sort_unstable();
        tokens.dedup();
        let extensions: Vec<String> = tokens.iter().map(|token| format!(".{token}")).collect();
        let extension_of = |text: &str| extensions.iter().position(|extension| text.ends_with(extension.as_str()));
        let start_of = |text: &str| tokens.iter().position(|token| text.starts_with(token));
        for (at, extension) in extensions.iter().enumerate() {
            anchored(&inside.clone().ending(extension), &mut |rows, first| {
                for len in lens() {
                    let bound = near(len, words * EXTENSION_WORD_SCORE);
                    self.scan(&mut names, len, rows, bound, |text| {
                        if extension_of(text) == Some(at) && new(text, first) { rank(text).ok_or(ALONE) } else { Err(ALONE) }
                    });
                }
            });
        }
        for (at, token) in tokens.iter().enumerate() {
            let rows = inside.clone().starting(token);
            for len in lens() {
                let best = if len == token.len() { BEST_WORD_SCORE } else { START_SCORE };
                let bound = near(len, best + (words - 1) * best.max(INSIDE_SCORE_BOUND));
                self.scan(&mut names, len, &rows, bound, |text| {
                    let first = if anchors.is_some() { *token } else { "" };
                    if start_of(text) == Some(at) && extension_of(text).is_none() && new(text, first) { rank(text).ok_or(ALONE) } else { Err(ALONE) }
                });
            }
        }
        anchored(&inside, &mut |rows, first| {
            for len in lens() {
                let bound = near(len, words * INSIDE_SCORE_BOUND);
                self.scan(&mut names, len, rows, bound, |text| {
                    let other = start_of(text).is_none() && extension_of(text).is_none();
                    if other && new(text, first) { rank(text).ok_or(ALONE) } else { Err(ALONE) }
                });
            }
        });
    }

    /// The names that start with the first letter of a word and have its other
    /// letters in order, but not next to each other.
    fn find_scattered(&mut self, query: &NameQuery<'_>) {
        if query.substring_tokens.is_empty() {
            return;
        }
        let mut names = self.segment.names();
        let all = Candidates::all(self.segment.name_filter());
        let near = query.full.len()..=query.full.len() + MAX_INSERTED_BYTES;
        let weak = query.substring_tokens.iter().map(|token| scattered_score_bound(token)).max().unwrap_or(0);
        let bound = weak + (query.words() - 1) * EXTENSION_WORD_SCORE;
        for letter in first_letters(query.probe_tokens) {
            let rows = all.clone().starting(&letter).with_letters(query.letters);
            for len in query.min_name_bytes..LEN_BUCKETS - 1 {
                let near = near.contains(&len);
                let bound = if near { bound.max(NEAR_EXACT_SCORE) } else { bound } - length_cost(len);
                self.scan(&mut names, len, &rows, bound, |text| {
                    if near || query.words() > 1 {
                        let new = text.starts_with(letter.as_str())
                            && query.is_scattered_in(text)
                            && !query.is_in(text)
                            && !text.starts_with(query.full);
                        let score = if new { name_score(text, false, query.tokens, query.full) } else { None };
                        return score.ok_or(ALONE);
                    }
                    if !text.starts_with(letter.as_str()) {
                        return Err(letter.len());
                    }
                    let score = scattered_score(query.full, text)?;
                    if query.is_in(text) { Err(ALONE) } else { Ok(score - length_cost(len)) }
                });
            }
        }
    }

    /// The names with no order: those of 256 bytes and more, and those that the
    /// journal added since the last full write.
    fn find_unordered(&mut self, query: &NameQuery<'_>) {
        let segment = self.segment;
        let mut names = segment.names();
        let long = segment.base_names_of_len(LEN_BUCKETS - 1);
        self.floor_name = u32::MAX;
        for name in long.chain(segment.base_names()..segment.name_count()) {
            if name % CANCEL_CHECK_NAMES == 0 && (self.is_cancelled)() {
                return;
            }
            if segment.name_mask(name) & query.kinds != query.kinds {
                continue;
            }
            if let Some(score) = query.base_score(names.text(name)) {
                self.add(name, score, false, &[]);
            }
        }
    }

    /// The names that start with the query but for a typing error.
    fn find_misspelled(&mut self, query: &NameQuery<'_>, known: &[u32]) {
        let segment = self.segment;
        let mut names = segment.names();
        let closeness = Closeness::new(query);
        let edits = closeness.edits;
        let (first, second) = (closeness.query[0], closeness.query[1]);
        let all = query.tokens.iter().fold(Candidates::all(segment.name_filter()), |rows, token| {
            let rows = rows.with_letters(letters_more_than(token_errors(token), token));
            match certain_triples(token, edits) {
                Some(triples) => rows.with_one_of(triples),
                None => rows,
            }
        });
        // An error takes one of the letters at most.
        // A letter that a word has more often than it may have errors is there.
        let missing = edits.min(query.tokens.iter().map(|token| token_errors(token)).sum());
        let rows = all.clone().with_most_letters(query.letters, missing);
        let mut starts = vec![first.to_string(), second.to_string()];
        starts.dedup();
        let anchored: Vec<Candidates<'_>> = starts.iter().map(|letter| rows.clone().starting(letter)).collect();
        // A letter too many at the start of the name is one of the errors.
        let shifted = (edits == 2 || first == second)
            .then(|| all.with_most_letters(query.letters, missing.min(1)).with_second(first));
        for len in (query.full_chars - 1).max(1)..LEN_BUCKETS - 1 {
            let bucket = segment.base_names_of_len(len);
            let bound = closeness.rank(1, len) + DIRECTORY_BONUS;
            if bucket.is_empty() || !self.takes(bound, bucket.start) || (self.is_cancelled)() {
                continue;
            }
            // The rows can be good enough to need no second error.
            let edits = if self.takes(closeness.rank(edits, len) + DIRECTORY_BONUS, bucket.start) { edits } else { 1 };
            let mut read = |rows: &Candidates<'_>, start: Option<&String>| {
                let mut failed = Failed::default();
                rows.each(rows.within(len, bucket.clone()), |name| {
                    if !self.takes(bound, name) {
                        return false;
                    }
                    if failed.covers(name, &names) {
                        return true;
                    }
                    let text = names.text(name);
                    let new = match start {
                        Some(start) => text.starts_with(start.as_str()),
                        None => !starts.iter().any(|start| text.starts_with(start.as_str())),
                    };
                    if !new {
                        return true;
                    }
                    match closeness.distance(text, edits) {
                        Err(bytes) => failed = Failed { name, bytes },
                        Ok(distance) if query.has_words_of(text) => {
                            self.add(name, closeness.rank(distance, len), true, known);
                        }
                        Ok(_) => {}
                    }
                    true
                });
            };
            for (rows, start) in anchored.iter().zip(&starts) {
                read(rows, Some(start));
            }
            if let Some(rows) = &shifted {
                read(rows, None);
            }
        }
        self.floor_name = u32::MAX;
        for name in segment.base_names()..segment.name_count() {
            if (query.kinds & !segment.name_mask(name)).count_ones() as usize > missing {
                continue;
            }
            let text = names.text(name);
            if let Some(distance) = closeness.distance(text, edits).ok().filter(|_| query.has_words_of(text)) {
                let rank = closeness.rank(distance, text.len());
                self.add(name, rank, true, known);
            }
        }
    }
}

/// A name that is no match, and how much of its start says so: a name with the
/// same first `bytes` is none either.
#[derive(Clone, Copy)]
struct Failed {
    name: usize,
    bytes: usize,
}

/// Only the whole name says that it is no match.
const ALONE: usize = usize::MAX;

impl Default for Failed {
    fn default() -> Self {
        Self { name: 0, bytes: ALONE }
    }
}

impl Failed {
    /// `name`, which comes later in the same bucket, starts like this one.
    fn covers(&mut self, name: usize, names: &NameReader<'_>) -> bool {
        if self.bytes == ALONE || name / 16 != self.name / 16 || !(self.name + 1..=name).all(|name| names.shared(name) >= self.bytes) {
            return false;
        }
        self.name = name;
        true
    }
}

/// The first letters of `words`.
fn first_letters(words: &[&str]) -> Vec<String> {
    let mut letters: Vec<String> = words.iter().filter_map(|word| word.chars().next()).map(String::from).collect();
    letters.sort_unstable();
    letters.dedup();
    letters
}

/// The typing errors that a word of the query may have.
fn token_errors(token: &str) -> usize {
    match token.chars().count() {
        0..=3 => 0,
        4..=7 => 1,
        _ => 2,
    }
}

/// Triples of a word, of which a name with `errors` errors has at least one:
/// an error touches two neighbors at most, and a letter is between the triples.
/// None when the word is too short.
fn certain_triples(word: &str, errors: usize) -> Option<impl Iterator<Item = [u8; 3]> + '_> {
    let bytes = word.as_bytes();
    let enough = word.is_ascii() && bytes.len() >= errors * 4 + 3;
    enough.then(|| (0..=errors).map(|at| [bytes[at * 4], bytes[at * 4 + 1], bytes[at * 4 + 2]]))
}

impl NameQuery<'_> {
    /// `name` has the letters of each word in order, but for the errors that
    /// the word may have: "chorme" is five letters of "chrome" and one error.
    fn has_words_of(&self, name: &str) -> bool {
        self.tokens.iter().all(|token| {
            let wanted = token.chars().count() - token_errors(token);
            letters_in_order(token, name) >= wanted
        })
    }
}

/// The length of the longest common subsequence of a word and a name.
fn letters_in_order(word: &str, name: &str) -> usize {
    let mut row = vec![0usize; word.chars().count() + 1];
    for letter in name.chars() {
        let mut before = 0;
        for (at, wanted) in word.chars().enumerate() {
            let here = row[at + 1];
            row[at + 1] = if wanted == letter { before + 1 } else { here.max(row[at]) };
            before = here;
        }
    }
    row[word.chars().count()]
}

impl Segment {
    pub(super) fn candidate(&self, hit: &Hit) -> CandidateEntry {
        let entry = hit.index as usize;
        let is_directory = self.flags_of(entry) & FLAG_DIRECTORY != 0;
        CandidateEntry {
            id: i64::from(self.slot) << 32 | i64::from(hit.index),
            display_path: self.path_of(hit.index),
            lower_name: self.names().text(hit.name as usize).to_string(),
            is_directory,
            score: hit.score,
        }
    }
}

impl FileStore {
    /// The best `limit` rows for a query and, when no name is a strong match,
    /// more rows and the names with a typing error.
    pub fn candidates(
        &self,
        query: &NameQuery<'_>,
        limit: usize,
        typos: bool,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> IndexCandidates {
        let inner = self.read();
        let mut wanted = limit;
        let mut hits = inner.best_hits(query, wanted, is_cancelled);
        if typos && query.wants_typos() && !is_cancelled() && !inner.has_strong_hit(&hits, query) {
            let weak = ((6 + limit / 4) * 15).max(MIN_WEAK_ROWS);
            if hits.len() >= wanted {
                hits = inner.best_hits(query, weak, is_cancelled);
            }
            wanted = weak;
            let closeness = Closeness::new(query);
            for hit in &mut hits {
                let segment = inner.seg(hit.seg);
                let mut names = segment.names();
                let name = names.text(hit.name as usize);
                if let Ok(distance) = closeness.distance(name, closeness.edits) {
                    let flags = segment.flags_of(hit.index as usize);
                    hit.score = closeness.rank(distance, name.len()) + entry_score(flags);
                    hit.typo = true;
                }
            }
            let misspelled = inner.misspelled_hits(query, &hits, is_cancelled);
            hits.extend(misspelled);
            inner.rank(&mut hits, wanted);
        }
        if is_cancelled() {
            return IndexCandidates::default();
        }
        let mut found = IndexCandidates::default();
        for hit in &hits {
            let entry = timed(6, || inner.seg(hit.seg).candidate(hit));
            if hit.typo {
                found.typos.push((entry, hit.score));
            } else {
                found.entries.push(entry);
            }
        }
        found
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
            let base = |hit: &Hit| (hit.name as usize) < self.seg(hit.seg).base_names();
            if left.seg == right.seg && (left.name == right.name || (base(left) && base(right))) {
                // Base names are sorted by length, then by text.
                return left.name.cmp(&right.name);
            }
            let (left_segment, right_segment) = (self.seg(left.seg), self.seg(right.seg));
            let (mut left_names, mut right_names) = (left_segment.names(), right_segment.names());
            let left_name = left_names.text(left.name as usize);
            let right_name = right_names.text(right.name as usize);
            left_name.len().cmp(&right_name.len()).then_with(|| left_name.cmp(right_name))
        })
    }

    fn places(&self, hit: &Hit) -> u32 {
        if hit.places == NO_PLACES { self.seg(hit.seg).places_of(hit.index) } else { hit.places }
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
                hit.places = self.places(hit);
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
                hits[index - 1].places = self.places(&hits[index - 1]);
                hits[index].places = self.places(&hits[index]);
            }
        }
        hits.sort_unstable_by(|a, b| self.compare(a, b));
    }

    /// The best `wanted` rows without a typing error.
    fn best_hits(&self, query: &NameQuery<'_>, wanted: usize, is_cancelled: &(dyn Fn() -> bool + Sync)) -> Vec<Hit> {
        let mut hits = Vec::new();
        if wanted == 0 || query.full.is_empty() {
            return hits;
        }
        for segment in self.segments() {
            hits.append(&mut Best::of(self, segment, wanted, is_cancelled, |best| {
                timed(0, || best.find_starts(query));
                if query.long {
                    timed(1, || best.find_inside(query));
                    timed(2, || best.find_scattered(query));
                }
                timed(3, || best.find_unordered(query));
            }));
        }
        timed(5, || self.rank(&mut hits, wanted));
        hits
    }

    fn misspelled_hits(
        &self,
        query: &NameQuery<'_>,
        rows: &[Hit],
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        let mut hits = Vec::new();
        for segment in self.segments() {
            let mut known: Vec<u32> =
                rows.iter().filter(|hit| hit.seg == segment.slot).map(|hit| hit.index).collect();
            known.sort_unstable();
            let mut found = Best::of(self, segment, MAX_TYPO_HITS, is_cancelled, |best| {
                timed(4, || best.find_misspelled(query, &known));
            });
            hits.append(&mut found);
        }
        self.rank(&mut hits, MAX_TYPO_HITS);
        hits
    }

    fn has_strong_hit(&self, hits: &[Hit], query: &NameQuery<'_>) -> bool {
        hits.iter().any(|hit| {
            let segment = self.seg(hit.seg);
            let directory = segment.flags_of(hit.index as usize) & FLAG_DIRECTORY != 0;
            is_strong_match(segment.names().text(hit.name as usize), directory, query.tokens, query.full)
        })
    }
}

/// See [`Closeness::distance`].
const MAX_EDITS: usize = 2;

/// How far a name is from a query with typing errors.
struct Closeness {
    query: Vec<char>,
    words: i32,
    edits: usize,
}

impl Closeness {
    fn new(query: &NameQuery<'_>) -> Self {
        Self {
            query: query.full.chars().collect(),
            words: query.words(),
            edits: if query.full_chars >= 8 { MAX_EDITS } else { 1 },
        }
    }

    /// The score of a name of `len` bytes at `distance`.
    fn rank(&self, distance: usize, len: usize) -> i32 {
        CLOSE_TYPO_SCORE * self.words + (TYPO_FAR - distance) as i32 * CLOSE_EDIT_STEP - length_cost(len)
    }

    /// The typing errors (a letter too many, too few, or wrong, or two swapped)
    /// from the query to the start of `name`: `edits` at most. The error is the
    /// length of the start of the name that has too many.
    fn distance(&self, name: &str, edits: usize) -> Result<usize, usize> {
        let query = &self.query[..];
        let mut start = name.chars();
        let (first, second) = (start.next().ok_or(ALONE)?, start.next());
        if first != query[0] && Some(&first) != query.get(1) && second != Some(query[0]) {
            return Err(first.len_utf8() + second.map_or(0, char::len_utf8));
        }
        DISTANCES.fetch_add(1, AtomicOrdering::Relaxed);
        // The distances of the starts of the query to one start of the name:
        // only of those with about its length. Entry `edits` has the same one.
        const WIDTH: usize = MAX_EDITS * 2 + 1;
        let mut before = [TYPO_FAR; WIDTH + 1];
        let mut last = before;
        for (more, distance) in last[edits..=edits * 2].iter_mut().enumerate() {
            *distance = more;
        }
        let (mut least, mut found, mut previous) = (0, TYPO_FAR, '\0');
        for (index, (at, letter)) in name.char_indices().take(query.len() + 1).enumerate() {
            let length = index + 1;
            let mut row = [TYPO_FAR; WIDTH + 1];
            let mut best = TYPO_FAR;
            for entry in 0..=edits * 2 {
                let Some(column) = (length + entry).checked_sub(edits).filter(|&column| column <= query.len()) else {
                    continue;
                };
                let mut cell = last[entry + 1] + 1;
                if column == 0 {
                    cell = length;
                } else {
                    let wanted = query[column - 1];
                    cell = cell.min(last[entry] + usize::from(wanted != letter));
                    if entry > 0 {
                        cell = cell.min(row[entry - 1] + 1);
                    }
                    if index > 0 && column > 1 && wanted == previous && query[column - 2] == letter {
                        cell = cell.min(before[entry] + 1);
                    }
                }
                row[entry] = cell;
                best = best.min(cell);
                if column == query.len() && length + 1 >= query.len() {
                    found = found.min(cell);
                }
            }
            // Two swapped letters reach over one row.
            if best > edits && least >= edits {
                return if found <= edits { Ok(found) } else { Err(at + letter.len_utf8()) };
            }
            (before, last) = (last, row);
            (least, previous) = (best, letter);
        }
        if found <= edits { Ok(found) } else { Err(ALONE) }
    }
}
pub static TIMES: [std::sync::atomic::AtomicUsize; 8] = [const { std::sync::atomic::AtomicUsize::new(0) }; 8];
pub fn timed<R>(at: usize, run: impl FnOnce() -> R) -> R {
    let started = std::time::Instant::now();
    let result = run();
    TIMES[at].fetch_add(started.elapsed().as_nanos() as usize, AtomicOrdering::Relaxed);
    result
}
pub static DISTANCES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
