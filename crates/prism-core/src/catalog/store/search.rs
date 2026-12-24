//! Search over the names of the store.
//!
//! Most keys read a few hundred of the names, so a search is one thread's work
//! of some ten microseconds. It goes through the names in steps:
//!
//! 1. the names that start with the query,
//! 2. the names that contain it, or each of its words,
//! 3. the names that only have its letters in order,
//! 4. when no name was a strong match: the names that start with the query but
//!    for a typing error.
//!
//! A step reads the names that the `NameFilter` leaves, from short to long. It
//! stops where its best possible score is below the rows that the search has,
//! so the rows are the same as if it had read every name.

use std::cmp::Ordering;
use std::sync::atomic::Ordering as AtomicOrdering;

pub(super) use super::filter::char_mask;
use super::filter::{letters_in, letters_more_than, Candidates};
use super::names::NameReader;
use super::segment::{PathReader, Segment};
use super::{
    FileStore, Inner, VolumeSlot, FLAG_DEAD, FLAG_DIRECTORY, FLAG_PENALTY_MASK, LEN_BUCKETS, NO_PLACES,
    PENALTY_STEP,
};
use crate::catalog::search::{
    find_bytes, inside_score, is_strong_match, is_word_start, length_cost, name_score, scattered_score,
    scattered_score_bound, BEST_WORD_SCORE, DIRECTORY_BONUS, EXACT_SCORE, EXTENSION_WORD_SCORE, INSIDE_SCORE_BOUND,
    MAX_INSERTED_BYTES, NEAR_EXACT_SCORE, START_SCORE, STEM_SCORE, WORD_START_BONUS,
};
use crate::catalog::types::CandidateEntry;

/// Only the first words can stand for a name by their letters alone.
const PROBE_WORDS: usize = 4;
/// Rows more than wanted before the worst ones are dropped.
const SPARE_HITS: usize = 16;
/// Added names between two checks for a newer search.
const CANCEL_CHECK_NAMES: usize = 1 << 14;

const MIN_TYPO_QUERY_CHARS: usize = 3;
/// The weak rows that are looked at again for a typing error.
const WEAK_ROWS: usize = 270;
/// The rows that no other step finds.
const MAX_TYPO_ROWS: usize = 5;
/// The score of a name with a typing error, for each word of the query and for
/// each error less than [`TOO_FAR`].
const CLOSE_WORD_SCORE: i32 = 1_500;
const CLOSE_ERROR_STEP: i32 = 1_000;
const MAX_ERRORS: usize = 2;
const TOO_FAR: usize = MAX_ERRORS + 1;

/// What the store found for a query, best first.
#[derive(Default)]
pub struct IndexCandidates {
    pub entries: Vec<CandidateEntry>,
    /// Rows with a typing error, and their score.
    pub typos: Vec<(CandidateEntry, i32)>,
}

/// A query parsed once per search.
pub struct NameQuery<'a> {
    full: &'a str,
    chars: usize,
    words: &'a [&'a str],
    /// The words of three characters or more.
    long_words: Vec<&'a str>,
    probe_words: &'a [&'a str],
    /// The letters of all words, for the filter and for the added names.
    letters: u64,
    mask: u32,
}

impl<'a> NameQuery<'a> {
    pub fn new(full: &'a str, words: &'a [&'a str]) -> Self {
        Self {
            full,
            chars: full.chars().count(),
            words,
            long_words: words.iter().copied().filter(|word| word.chars().count() >= 3).collect(),
            probe_words: &words[..words.len().min(PROBE_WORDS)],
            letters: words.iter().fold(0, |letters, word| letters | letters_in(word)),
            mask: words.iter().fold(0, |mask, word| mask | char_mask(word)),
        }
    }

    pub(in super::super) fn admits(&self, name: &str) -> bool {
        // One or two characters find only names that start with them.
        name.starts_with(self.full) || (self.chars >= 3 && (self.is_inside(name) || self.is_scattered_in(name)))
    }

    /// Every word of three characters or more is in `name`.
    fn is_inside(&self, name: &str) -> bool {
        !self.long_words.is_empty()
            && self.long_words.iter().all(|word| find_bytes(name.as_bytes(), word.as_bytes()).is_some())
    }

    /// `name` starts with the first letter of a word and has its other letters
    /// in order.
    fn is_scattered_in(&self, name: &str) -> bool {
        self.probe_words.iter().any(|word| {
            if word.is_ascii() {
                // The bytes of a letter outside ASCII are none of these.
                in_order(word.bytes(), name.bytes())
            } else {
                in_order(word.chars(), name.chars())
            }
        })
    }

    fn score(&self, name: &str) -> Option<i32> {
        name_score(name, false, self.words, self.full)
    }

    fn word_count(&self) -> i32 {
        self.words.len() as i32
    }

    /// The lengths of the names that can match, but for the longest names.
    fn lengths(&self) -> std::ops::Range<usize> {
        self.words.iter().map(|word| word.len()).max().unwrap_or(0)..LEN_BUCKETS - 1
    }

    /// `bound` for the names of `len` bytes. A name of about the length of the
    /// query can be the query with one more character.
    fn bound(&self, bound: i32, len: usize) -> i32 {
        let near = (1..=MAX_INSERTED_BYTES).contains(&len.wrapping_sub(self.full.len()));
        if near { bound.max(NEAR_EXACT_SCORE) } else { bound - length_cost(len) }
    }

    fn wants_typos(&self) -> bool {
        self.full.chars().filter(|c| c.is_alphanumeric()).count() >= MIN_TYPO_QUERY_CHARS
    }

    /// `name` has the letters of each word in order, but for the errors that
    /// the word may have: "chorme" is five letters of "chrome" and one error.
    fn has_words_with_errors(&self, name: &str) -> bool {
        self.words.iter().all(|word| letters_in_order(word, name) + errors_in(word) >= word.chars().count())
    }
}

/// `wanted` starts `letters`, and its rest follows in order.
fn in_order<T: PartialEq>(mut wanted: impl Iterator<Item = T>, mut letters: impl Iterator<Item = T>) -> bool {
    match (wanted.next(), letters.next()) {
        (Some(first), Some(letter)) if first == letter => wanted.all(|next| letters.any(|letter| letter == next)),
        _ => false,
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

/// The typing errors that a word may have.
fn errors_in(word: &str) -> usize {
    match word.chars().count() {
        0..=3 => 0,
        4..=7 => 1,
        _ => MAX_ERRORS,
    }
}

/// The first letters of some words, each one once.
fn first_letters(words: &[&str]) -> Vec<String> {
    let mut letters: Vec<String> = words.iter().filter_map(|word| word.chars().next()).map(String::from).collect();
    letters.sort_unstable();
    letters.dedup();
    letters
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
pub(super) struct Hit {
    pub(super) score: i32,
    pub(super) index: u32,
    pub(super) name: u32,
    pub(super) seg: VolumeSlot,
    pub(super) typo: bool,
    pub(super) places: u32,
}

/// What the flags of an entry add to the score of its name.
fn entry_score(flags: u16) -> i32 {
    let bonus = if flags & FLAG_DIRECTORY != 0 { DIRECTORY_BONUS } else { 0 };
    bonus - i32::from(flags & FLAG_PENALTY_MASK) * PENALTY_STEP
}

/// Why a name is no match: as many bytes of its start say so. A later name of
/// the same length with this start does not match either.
type NoMatch = usize;
/// Only the whole name says it.
const THIS_NAME: NoMatch = usize::MAX;
/// All later names of this length are no matches.
const LATER_NAMES: NoMatch = 0;

/// `name` starts with `key`. The names of a length are in the order of their
/// text.
fn follows(name: &str, key: &str) -> Result<(), NoMatch> {
    let same = name.bytes().zip(key.bytes()).take_while(|(a, b)| a == b).count();
    if same == key.len() {
        Ok(())
    } else if name.as_bytes().get(same) > key.as_bytes().get(same) {
        Err(LATER_NAMES)
    } else {
        Err(same + 1)
    }
}

/// The best rows of one segment so far.
struct Best<'s> {
    inner: &'s Inner,
    segment: &'s Segment,
    is_cancelled: &'s (dyn Fn() -> bool + Sync),
    wanted: usize,
    /// These entries are rows already, in ascending order.
    known: &'s [u32],
    /// The rows have a typing error.
    typo: bool,
    hits: Vec<Hit>,
    /// A row must have at least this score, and on a tie a name up to
    /// `floor_name`, to be one of the best.
    floor_score: i32,
    floor_name: usize,
    /// Entries below a folder that is gone.
    hidden: usize,
}

impl<'s> Best<'s> {
    fn new(inner: &'s Inner, segment: &'s Segment, wanted: usize, is_cancelled: &'s (dyn Fn() -> bool + Sync)) -> Self {
        Self {
            inner,
            segment,
            is_cancelled,
            wanted,
            known: &[],
            typo: false,
            hits: Vec::with_capacity(wanted + SPARE_HITS),
            floor_score: i32::MIN,
            floor_name: usize::MAX,
            hidden: 0,
        }
    }

    /// A row of `name` with `score` can be one of the best. The numbers of the
    /// base names have the order of a tie; those of added names have none.
    #[inline]
    fn takes(&self, score: i32, name: usize) -> bool {
        score > self.floor_score
            || (score == self.floor_score && (name <= self.floor_name || name >= self.segment.base_names()))
    }

    fn add(&mut self, name: usize, name_score: i32) {
        let segment = self.segment;
        if !self.takes(name_score + DIRECTORY_BONUS, name) {
            return;
        }
        // The base has the entries of a name best first.
        let mut added = 0;
        for entry in segment.base_entries_of(name) {
            if segment.is_changed(entry) {
                continue;
            }
            let score = name_score + entry_score(segment.flags_of(entry));
            if added == self.wanted || !self.takes(score, name) {
                break;
            }
            added += usize::from(self.add_entry(entry as u32, name, name_score));
        }
        for entry in segment.changed_entries_of(name) {
            self.add_entry(entry, name, name_score);
        }
        if self.floor_score == i32::MIN && self.hits.len() >= self.wanted {
            self.tighten();
        }
    }

    fn add_entry(&mut self, entry: u32, name: usize, name_score: i32) -> bool {
        let flags = self.segment.flags_of(entry as usize);
        let score = name_score + entry_score(flags);
        if flags & FLAG_DEAD != 0 || !self.takes(score, name) || self.known.binary_search(&entry).is_ok() {
            return false;
        }
        if !self.segment.parent_alive(entry as usize) {
            self.hidden += 1;
            return false;
        }
        let (name, seg) = (name as u32, self.segment.slot);
        self.hits.push(Hit { score, index: entry, name, seg, typo: self.typo, places: NO_PLACES });
        if self.hits.len() >= self.wanted + SPARE_HITS {
            self.tighten();
        }
        true
    }

    fn tighten(&mut self) {
        self.inner.keep_best(&mut self.hits, self.wanted);
        if let Some(edge) = self.hits.iter().max_by(|a, b| self.inner.compare_names(a, b)) {
            self.floor_score = edge.score;
            self.floor_name = edge.name as usize;
            if self.floor_name >= self.segment.base_names() {
                self.floor_name = usize::MAX;
            }
        }
    }

    /// Reads the candidates of `len` bytes while `bound` can enter the result.
    /// `score` gives the score of a name.
    fn scan(
        &mut self,
        names: &mut NameReader<'_>,
        len: usize,
        candidates: &Candidates<'_>,
        bound: i32,
        mut score: impl FnMut(&str) -> Result<i32, NoMatch>,
    ) {
        let range = candidates.within(len, self.segment.base.names.of_len(len));
        let bound = bound + DIRECTORY_BONUS;
        if range.is_empty() || !self.takes(bound, range.start) || (self.is_cancelled)() {
            return;
        }
        // The last name that was no match, and the reason.
        let mut last = (0, THIS_NAME);
        candidates.each(range, |name| {
            if !self.takes(bound, name) {
                return false;
            }
            if last.1 != THIS_NAME && names.starts_like(name, last.0, last.1) {
                last.0 = name;
                return true;
            }
            match score(names.text(name)) {
                Ok(score) => self.add(name, score),
                Err(LATER_NAMES) => return false,
                Err(reason) => last = (name, reason),
            }
            true
        });
    }

    // --- Steps

    /// The names that start with the query.
    fn find_starts(&mut self, query: &NameQuery<'_>) {
        let mut names = self.segment.names();
        let all = Candidates::all(self.segment.name_filter());
        let (full, stem) = (query.full, format!("{}.", query.full));
        // The query and an extension scores far above the other names that start
        // with the query, also when it is long.
        let stems = all.clone().starting(&stem).with_letters(letters_in(&stem));
        for len in stem.len()..LEN_BUCKETS - 1 {
            self.scan(&mut names, len, &stems, STEM_SCORE, |text| {
                follows(text, &stem)?;
                query.score(text).ok_or(THIS_NAME)
            });
        }
        let starts = all.starting(full).with_letters(letters_in(full));
        let bound = if query.word_count() == 1 { START_SCORE } else { query.word_count() * BEST_WORD_SCORE };
        for len in full.len()..LEN_BUCKETS - 1 {
            let bound = if len == full.len() { EXACT_SCORE } else { query.bound(bound, len) };
            self.scan(&mut names, len, &starts, bound, |text| {
                follows(text, full)?;
                query.score(text).filter(|_| !text.starts_with(&stem)).ok_or(THIS_NAME)
            });
        }
    }

    /// The other names that contain the only word of the query.
    fn find_word(&mut self, query: &NameQuery<'_>) {
        let mut names = self.segment.names();
        let word = query.full;
        let anywhere = Candidates::all(self.segment.name_filter()).containing(word).with_letters(query.letters);
        // The start of a word inside the name scores more than any other place.
        let word_starts = anywhere.clone().with_word(word);
        let steps = [(word_starts, INSIDE_SCORE_BOUND, true), (anywhere, INSIDE_SCORE_BOUND - WORD_START_BONUS, false)];
        for (candidates, bound, at_word_start) in steps {
            for len in query.lengths() {
                self.scan(&mut names, len, &candidates, query.bound(bound, len), |text| {
                    let place = find_bytes(text.as_bytes(), word.as_bytes()).filter(|&place| place > 0);
                    let place = place.filter(|&place| is_word_start(text, place) == at_word_start).ok_or(THIS_NAME)?;
                    if len <= word.len() + MAX_INSERTED_BYTES {
                        return query.score(text).ok_or(THIS_NAME);
                    }
                    Ok(inside_score(text, place) - length_cost(len))
                });
            }
        }
    }

    /// The other names that contain the words of the query. With short words
    /// only, those that start with one of their letters.
    fn find_words(&mut self, query: &NameQuery<'_>) {
        let mut names = self.segment.names();
        let mut words = query.words.to_vec();
        words.sort_unstable();
        words.dedup();
        let extensions: Vec<String> = words.iter().map(|word| format!(".{word}")).collect();
        let place_of = |text: &str| {
            let extension = extensions.iter().position(|extension| text.ends_with(extension.as_str()));
            let start = || words.iter().position(|word| text.starts_with(word));
            extension.map(Place::Extension).or_else(|| start().map(Place::Start)).unwrap_or(Place::Other)
        };
        let all = Candidates::all(self.segment.name_filter()).with_letters(query.letters);
        let inside = query.long_words.iter().fold(all, |names, word| names.containing(word));
        let mut step = |candidates: &Candidates<'_>, first: &str, place: Place, bound: &dyn Fn(usize) -> i32| {
            for len in query.lengths() {
                self.scan(&mut names, len, candidates, query.bound(bound(len), len), |text| {
                    let new = place_of(text) == place
                        && text.starts_with(first)
                        && !text.starts_with(query.full)
                        && if query.long_words.is_empty() { query.is_scattered_in(text) } else { query.is_inside(text) };
                    if new { query.score(text).ok_or(THIS_NAME) } else { Err(THIS_NAME) }
                });
            }
        };
        let firsts = if query.long_words.is_empty() { first_letters(query.probe_words) } else { vec![String::new()] };
        // The highest scores first: a word that is the extension, then a word at
        // the start of the name.
        let count = query.word_count();
        for (at, extension) in extensions.iter().enumerate() {
            for first in &firsts {
                let candidates = inside.clone().starting(first).ending(extension);
                step(&candidates, first, Place::Extension(at), &|_| count * EXTENSION_WORD_SCORE);
            }
        }
        for (at, word) in words.iter().enumerate() {
            step(&inside.clone().starting(word), word, Place::Start(at), &|len| {
                // "re report": a name can start with more than one of the words.
                count * if len == word.len() { BEST_WORD_SCORE } else { START_SCORE }
            });
        }
        for first in &firsts {
            step(&inside.clone().starting(first), first, Place::Other, &|_| count * INSIDE_SCORE_BOUND);
        }
    }

    /// The names that start with the first letter of a word and have its other
    /// letters in order, but do not contain the words.
    fn find_scattered(&mut self, query: &NameQuery<'_>) {
        let mut names = self.segment.names();
        let all = Candidates::all(self.segment.name_filter()).with_letters(query.letters);
        // At least one of the long words is scattered.
        let weak = query.long_words.iter().map(|word| scattered_score_bound(word)).max().unwrap_or(0);
        let bound = weak + (query.word_count() - 1) * EXTENSION_WORD_SCORE;
        for first in first_letters(query.probe_words) {
            let candidates = all.clone().starting(&first);
            for len in query.lengths() {
                self.scan(&mut names, len, &candidates, query.bound(bound, len), |text| {
                    if !text.starts_with(first.as_str()) {
                        return Err(first.len());
                    }
                    if query.word_count() == 1 {
                        scattered_score(query.full, text)?;
                    }
                    let new = query.is_scattered_in(text) && !query.is_inside(text) && !text.starts_with(query.full);
                    if new { query.score(text).ok_or(THIS_NAME) } else { Err(THIS_NAME) }
                });
            }
        }
    }

    /// The names that start with the query but for a typing error.
    fn find_misspelled(&mut self, query: &NameQuery<'_>) {
        let mut names = self.segment.names();
        let close = Closeness::new(query);
        // A letter that a word has more often than errors is in the name, and an
        // error takes one of the others at most.
        let certain = query.words.iter().fold(Candidates::all(self.segment.name_filter()), |names, word| {
            let names = names.with_letters(letters_more_than(errors_in(word), word));
            match certain_triples(word, close.errors) {
                Some(triples) => names.containing_one_of(triples),
                None => names,
            }
        });
        let missing = close.errors.min(query.words.iter().map(|word| errors_in(word)).sum());
        let mut firsts = vec![close.query[0].to_string(), close.query[1].to_string()];
        firsts.dedup();
        let mut steps: Vec<(Option<&str>, Candidates<'_>)> = firsts
            .iter()
            .map(|first| (Some(first.as_str()), certain.clone().with_most_letters(query.letters, missing).starting(first)))
            .collect();
        if close.errors > 1 || firsts.len() == 1 {
            // The name has a letter before the query, which is an error too.
            let names = certain.with_most_letters(query.letters, missing.min(1)).with_second(close.query[0]);
            steps.push((None, names));
        }
        for len in query.chars.saturating_sub(1).max(1)..LEN_BUCKETS - 1 {
            for (first, candidates) in &steps {
                // The rows can be good enough to need no second error.
                let more = self.takes(close.score(close.errors, len) + DIRECTORY_BONUS, 0);
                let errors = if more { close.errors } else { 1 };
                self.scan(&mut names, len, candidates, close.score(1, len), |text| {
                    let other = match first {
                        Some(first) => !text.starts_with(first),
                        None => firsts.iter().any(|first| text.starts_with(first.as_str())),
                    };
                    if other {
                        return Err(THIS_NAME);
                    }
                    let distance = close.distance(text, errors)?;
                    if query.has_words_with_errors(text) { Ok(close.score(distance, len)) } else { Err(THIS_NAME) }
                });
            }
        }
        for name in self.segment.base_names()..self.segment.name_count() {
            if (query.mask & !self.segment.added_name_mask(name)).count_ones() as usize > missing {
                continue;
            }
            let text = names.text(name);
            if let Ok(distance) = close.distance(text, close.errors) {
                if query.has_words_with_errors(text) {
                    self.add(name, close.score(distance, text.len()));
                }
            }
        }
    }

    /// The names outside the steps: those of 256 bytes and more, and those that
    /// the journal added since the base was written.
    fn find_others(&mut self, query: &NameQuery<'_>) {
        let segment = self.segment;
        let mut names = segment.names();
        let added = segment.base_names()..segment.name_count();
        for name in segment.base.names.of_len(LEN_BUCKETS - 1).chain(added) {
            if name.is_multiple_of(CANCEL_CHECK_NAMES) && (self.is_cancelled)() {
                return;
            }
            if name >= segment.base_names() && segment.added_name_mask(name) & query.mask != query.mask {
                continue;
            }
            let text = names.text(name);
            if let Some(score) = query.score(text).filter(|_| query.admits(text)) {
                self.add(name, score);
            }
        }
    }
}

/// Where a name has a word of the query (by its number) that scores the most.
#[derive(PartialEq, Eq)]
enum Place {
    Extension(usize),
    Start(usize),
    Other,
}

/// Triples of a word, of which a name with `errors` errors has one at least: an
/// error touches two neighbors at most, and a letter is between the triples.
/// None when the word is too short.
fn certain_triples(word: &str, errors: usize) -> Option<impl Iterator<Item = [u8; 3]> + '_> {
    let bytes = word.as_bytes();
    let enough = word.is_ascii() && bytes.len() >= errors * 4 + 3;
    enough.then(|| (0..=errors).map(|at| [bytes[at * 4], bytes[at * 4 + 1], bytes[at * 4 + 2]]))
}

/// How far a name is from a query with typing errors.
struct Closeness {
    query: Vec<char>,
    words: i32,
    /// The errors that the whole query may have.
    errors: usize,
}

impl Closeness {
    /// `query` has at least three letters.
    fn new(query: &NameQuery<'_>) -> Self {
        let errors = if query.chars >= 8 { MAX_ERRORS } else { 1 };
        Self { query: query.full.chars().collect(), words: query.word_count(), errors }
    }

    /// The score of a name of `len` bytes at `distance`.
    fn score(&self, distance: usize, len: usize) -> i32 {
        CLOSE_WORD_SCORE * self.words + (TOO_FAR - distance) as i32 * CLOSE_ERROR_STEP - length_cost(len)
    }

    /// The typing errors from the query to the start of `name`, at most
    /// `errors`: a letter too many, too few or wrong, or two swapped letters.
    fn distance(&self, name: &str, errors: usize) -> Result<usize, NoMatch> {
        let query = &self.query[..];
        let mut start = name.chars();
        let (first, second) = (start.next().ok_or(THIS_NAME)?, start.next());
        if first != query[0] && first != query[1] && second != Some(query[0]) {
            return Err(first.len_utf8() + second.map_or(0, char::len_utf8));
        }
        // The distances of the starts of the query to one start of the name, for
        // those with about its length: the entry `errors` has the same length.
        // One more entry stands for all that are too far.
        const ENTRIES: usize = MAX_ERRORS * 2 + 2;
        let mut before = [TOO_FAR; ENTRIES];
        let mut last = [TOO_FAR; ENTRIES];
        for (more, distance) in last[errors..=errors * 2].iter_mut().enumerate() {
            *distance = more;
        }
        let (mut least, mut found, mut previous) = (0, TOO_FAR, '\0');
        for (index, (at, letter)) in name.char_indices().take(query.len() + 1).enumerate() {
            let length = index + 1;
            let mut row = [TOO_FAR; ENTRIES];
            for entry in 0..=errors * 2 {
                let Some(chars) = (length + entry).checked_sub(errors).filter(|&chars| chars <= query.len()) else {
                    continue;
                };
                let Some(wanted) = chars.checked_sub(1).map(|at| query[at]) else {
                    row[entry] = length;
                    continue;
                };
                let mut distance = (last[entry] + usize::from(wanted != letter)).min(last[entry + 1] + 1);
                if entry > 0 {
                    distance = distance.min(row[entry - 1] + 1);
                }
                if index > 0 && chars > 1 && wanted == previous && query[chars - 2] == letter {
                    distance = distance.min(before[entry] + 1);
                }
                row[entry] = distance;
                if chars == query.len() && length + 1 >= query.len() {
                    found = found.min(distance);
                }
            }
            let best = row.into_iter().min().unwrap_or(TOO_FAR);
            // Two swapped letters reach over one row.
            if best > errors && least >= errors {
                return if found <= errors { Ok(found) } else { Err(at + letter.len_utf8()) };
            }
            (before, last) = (last, row);
            (least, previous) = (best, letter);
        }
        if found <= errors { Ok(found) } else { Err(THIS_NAME) }
    }
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

impl Segment {
    /// `paths` is of this segment.
    pub(super) fn candidate(&self, hit: &Hit, paths: &mut PathReader<'_>) -> CandidateEntry {
        CandidateEntry {
            id: i64::from(self.slot) << 32 | i64::from(hit.index),
            display_path: paths.path(hit.index),
            lower_name: self.names().text(hit.name as usize).to_string(),
            is_directory: self.flags_of(hit.index as usize) & FLAG_DIRECTORY != 0,
            score: hit.score,
        }
    }
}

impl FileStore {
    /// An entry has this lowercase name, or had it since the last full write.
    pub fn has_name(&self, lower: &str) -> bool {
        self.read().segments().any(|segment| segment.find_name(lower).is_some())
    }

    /// The best `limit` rows for a query. With `typos`, names with a typing
    /// error stand in when no name is a strong match.
    pub fn candidates(
        &self,
        query: &NameQuery<'_>,
        limit: usize,
        typos: bool,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> IndexCandidates {
        let mut found = IndexCandidates::default();
        let inner = self.read();
        let mut hits = inner.best_hits(query, limit, is_cancelled);
        if typos && query.wants_typos() && !inner.has_strong_hit(&hits, query) {
            hits = inner.close_hits(query, hits, limit, is_cancelled);
        }
        if is_cancelled() {
            return found;
        }
        let mut paths: Vec<_> = inner.segs.iter().map(|segment| segment.as_ref().map(Segment::paths)).collect();
        for hit in &hits {
            let Some(paths) = paths.get_mut(usize::from(hit.seg)).and_then(Option::as_mut) else { continue };
            let entry = inner.seg(hit.seg).candidate(hit, paths);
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
    /// The best `wanted` rows without a typing error.
    fn best_hits(&self, query: &NameQuery<'_>, wanted: usize, is_cancelled: &(dyn Fn() -> bool + Sync)) -> Vec<Hit> {
        let mut hits = Vec::new();
        if wanted == 0 || query.words.is_empty() {
            return hits;
        }
        for segment in self.segments() {
            let mut best = Best::new(self, segment, wanted, is_cancelled);
            best.find_starts(query);
            if query.chars >= 3 {
                if query.word_count() == 1 {
                    best.find_word(query);
                } else {
                    best.find_words(query);
                }
                if !query.long_words.is_empty() {
                    best.find_scattered(query);
                }
            }
            best.find_others(query);
            segment.hidden_seen.fetch_add(best.hidden, AtomicOrdering::Relaxed);
            hits.append(&mut best.hits);
        }
        self.rank(&mut hits, wanted);
        hits
    }

    /// The best rows when all of `hits` are weak: a name with a typing error
    /// ranks above the names that only have the letters of the query.
    fn close_hits(
        &self,
        query: &NameQuery<'_>,
        mut hits: Vec<Hit>,
        limit: usize,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        if hits.len() >= limit {
            hits = self.best_hits(query, limit.max(WEAK_ROWS), is_cancelled);
        }
        let close = Closeness::new(query);
        for hit in &mut hits {
            let segment = self.seg(hit.seg);
            let mut names = segment.names();
            let name = names.text(hit.name as usize);
            if let Ok(distance) = close.distance(name, close.errors) {
                hit.score = close.score(distance, name.len()) + entry_score(segment.flags_of(hit.index as usize));
                hit.typo = true;
            }
        }
        let mut more = Vec::new();
        for segment in self.segments() {
            let here = hits.iter().filter(|hit| hit.seg == segment.slot);
            let mut known: Vec<u32> = here.map(|hit| hit.index).collect();
            known.sort_unstable();
            let mut best = Best::new(self, segment, MAX_TYPO_ROWS, is_cancelled);
            (best.known, best.typo) = (&known, true);
            best.find_misspelled(query);
            more.append(&mut best.hits);
        }
        self.rank(&mut more, MAX_TYPO_ROWS);
        hits.append(&mut more);
        self.rank(&mut hits, limit);
        hits
    }

    fn has_strong_hit(&self, hits: &[Hit], query: &NameQuery<'_>) -> bool {
        hits.iter().any(|hit| {
            let segment = self.seg(hit.seg);
            let directory = segment.flags_of(hit.index as usize) & FLAG_DIRECTORY != 0;
            is_strong_match(segment.names().text(hit.name as usize), directory, query.words, query.full)
        })
    }

    pub(super) fn compare(&self, left: &Hit, right: &Hit) -> Ordering {
        self.compare_names(left, right)
            .then_with(|| {
                // The base has the entries of a name in this order.
                let segment = self.seg(left.seg);
                let same = left.seg == right.seg && segment.is_ordered(left.index) && segment.is_ordered(right.index);
                if same { Ordering::Equal } else { self.places(left).cmp(&self.places(right)) }
            })
            .then_with(|| (left.seg, left.index).cmp(&(right.seg, right.index)))
    }

    fn compare_names(&self, left: &Hit, right: &Hit) -> Ordering {
        right.score.cmp(&left.score).then_with(|| {
            let is_base = |hit: &Hit| (hit.name as usize) < self.seg(hit.seg).base_names();
            if left.seg == right.seg && (left.name == right.name || (is_base(left) && is_base(right))) {
                // Base names are sorted by length, then by text.
                return left.name.cmp(&right.name);
            }
            let (left_segment, right_segment) = (self.seg(left.seg), self.seg(right.seg));
            let (left_name, right_name) = (left.name as usize, right.name as usize);
            left_segment.name_len(left_name).cmp(&right_segment.name_len(right_name)).then_with(|| {
                left_segment.names().text(left_name).cmp(right_segment.names().text(right_name))
            })
        })
    }

    fn places(&self, hit: &Hit) -> u32 {
        if hit.places == NO_PLACES { self.seg(hit.seg).places_of(hit.index) } else { hit.places }
    }

    /// Remembers the places of a hit that a comparison needs.
    fn fill_places(&self, hit: &mut Hit) {
        if !self.seg(hit.seg).is_ordered(hit.index) {
            hit.places = self.places(hit);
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

    fn rank(&self, hits: &mut Vec<Hit>, wanted: usize) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::store::{FsChange, FsNode, VolumeBackend, VolumeMeta};

    const ROOT: u64 = 5;
    const NAMES: usize = 1_200;
    const LONG_NAME: &str = "a-name-of-twenty-four-ch";

    fn node(record: u64, parent_record: u64, name: String, is_dir: bool) -> FsNode {
        FsNode { record, seq: 1, parent_record, name, is_dir, excluded: false, link: false }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % limit as u64) as usize
        }

        fn pick<'t>(&mut self, texts: &[&'t str]) -> &'t str {
            texts[self.below(texts.len())]
        }
    }

    /// Few parts, so that many names are alike and many scores are ties.
    fn name(random: &mut Random) -> String {
        const PARTS: &[&str] = &[
            "report", "re", "rep", "port", "Final", "pdf", "def", "note", "Invoice", "chrome", "2026", "11", "a", "b",
            "x1", "é", "naïve", "файл", "documents", "00ff3a9c41", "s",
        ];
        const JOINTS: &[&str] = &["-", "_", " ", "", ".", ""];
        const ENDS: &[&str] = &["", ".pdf", ".def", ".md", ".a", ".x1", ".notes"];
        let mut name = random.pick(PARTS).to_owned();
        for _ in 0..random.below(4) {
            name += random.pick(JOINTS);
            name += random.pick(PARTS);
        }
        name + random.pick(ENDS)
    }

    /// Folders of every size of penalty, so that the scores of one step reach into
    /// those of the next. Names of the base, and names, moves and removals that
    /// came after it.
    fn store() -> FileStore {
        let mut random = Random(77);
        let mut nodes: Vec<FsNode> = ["Users", "node_modules", "windows", "windows.old", "recovery", "rep", "port"]
            .iter()
            .enumerate()
            .map(|(at, name)| node(10 + at as u64, if at < 5 { ROOT } else { 10 }, name.to_string(), true))
            .collect();
        nodes.extend((0..NAMES as u64).map(|at| {
            let folder = 10 + random.below(7) as u64;
            node(100 + at, folder, name(&mut random), at % 23 == 0)
        }));
        nodes.push(node(90, 10, "report".repeat(50), false));
        // One character more scores as much as an extension with a penalty.
        nodes.push(node(91, 13, format!("{LONG_NAME}.txt"), false));
        nodes.push(node(92, 10, format!("{LONG_NAME}s"), false));
        nodes.push(node(93, 10, "tie-b.txt".into(), false));
        let store = FileStore::new();
        let meta = VolumeMeta {
            volume_id: "c".into(),
            mount_path: "C:\\".into(),
            root_record: ROOT,
            backend: VolumeBackend::Journal,
            journal_id: 1,
            next_usn: 1,
            exclusions: 0,
        };
        let slot = store.replace_volume(meta, nodes);
        let mut changes: Vec<FsChange> = (0..150)
            .map(|at| {
                // New records, and moves and new names of known ones.
                let record = if at % 3 == 0 { 100 + random.below(NAMES) as u64 } else { 9_000 + at };
                FsChange::Upsert(node(record, 10 + random.below(7) as u64, name(&mut random), false))
            })
            .collect();
        // Its number comes after the one of "tie-b.txt", the name before.
        changes.push(FsChange::Upsert(node(94, 10, "tie-a.txt".into(), false)));
        changes.extend((0..100).map(|_| FsChange::Remove { record: 100 + random.below(NAMES) as u64, seq: 1 }));
        store.apply(slot, &changes);
        store
    }

    /// The distance that `Closeness::distance` has to find, from the whole table.
    fn distance(query: &str, name: &str) -> Option<usize> {
        let query: Vec<char> = query.chars().collect();
        let name: Vec<char> = name.chars().take(query.len() + 1).collect();
        let errors = if query.len() >= 8 { 2 } else { 1 };
        if name[0] != query[0] && name[0] != query[1] && name.get(1) != Some(&query[0]) {
            return None;
        }
        let mut table = vec![vec![0usize; name.len() + 1]; query.len() + 1];
        for row in 0..=query.len() {
            for column in 0..=name.len() {
                table[row][column] = if row == 0 || column == 0 {
                    row + column
                } else {
                    let same = usize::from(query[row - 1] != name[column - 1]);
                    let mut best = (table[row - 1][column - 1] + same)
                        .min(table[row - 1][column] + 1)
                        .min(table[row][column - 1] + 1);
                    if row > 1 && column > 1 && query[row - 1] == name[column - 2] && query[row - 2] == name[column - 1] {
                        best = best.min(table[row - 2][column - 2] + 1);
                    }
                    best
                };
            }
        }
        let ends = query.len() - 1..=(query.len() + 1).min(name.len());
        ends.map(|column| table[query.len()][column]).min().filter(|&distance| distance <= errors)
    }

    /// The rows of a search that reads every name.
    fn reference(store: &FileStore, query: &NameQuery<'_>, limit: usize, typos: bool) -> Vec<String> {
        let inner = store.read();
        let hits_of = |score: &dyn Fn(&str) -> Option<i32>, typo: bool, but: &[Hit]| {
            let mut hits = Vec::new();
            for segment in inner.segments() {
                for index in 1..segment.entries() as u32 {
                    let (flags, name) = (segment.flags_of(index as usize), segment.name_of(index as usize));
                    let known = but.iter().any(|hit| hit.index == index);
                    if flags & FLAG_DEAD != 0 || known || !segment.parent_alive(index as usize) {
                        continue;
                    }
                    if let Some(score) = score(segment.names().text(name as usize)) {
                        let score = score + entry_score(flags);
                        hits.push(Hit { score, index, name, seg: segment.slot, typo, places: segment.places_of(index) });
                    }
                }
            }
            hits.sort_unstable_by(|a, b| inner.compare(a, b));
            hits
        };
        let score = |name: &str| query.score(name).filter(|_| query.admits(name));
        let mut hits = hits_of(&score, false, &[]);
        let weak = !inner.has_strong_hit(&hits[..hits.len().min(limit)], query);
        if typos && weak && query.wants_typos() {
            let close = Closeness::new(query);
            hits.truncate(limit.max(WEAK_ROWS));
            let close_score = |name: &str| distance(query.full, name).map(|distance| close.score(distance, name.len()));
            let others = |name: &str| close_score(name).filter(|_| query.has_words_with_errors(name));
            let others = hits_of(&others, true, &hits);
            for hit in &mut hits {
                let segment = inner.seg(hit.seg);
                if let Some(score) = close_score(segment.names().text(hit.name as usize)) {
                    hit.score = score + entry_score(segment.flags_of(hit.index as usize));
                }
            }
            hits.extend(others.into_iter().take(MAX_TYPO_ROWS));
            hits.sort_unstable_by(|a, b| inner.compare(a, b));
        }
        hits.truncate(limit);
        hits.iter().map(|hit| format!("{} {}", hit.score, inner.seg(hit.seg).path_of(hit.index))).collect()
    }

    fn found(store: &FileStore, query: &NameQuery<'_>, limit: usize, typos: bool) -> Vec<String> {
        let found = store.candidates(query, limit, typos, &|| false);
        let mut rows: Vec<(i32, String)> = found.typos.into_iter().map(|(row, score)| (score, row.display_path)).collect();
        // Both lists are in order, and a typing error has another score.
        rows.extend(found.entries.into_iter().map(|row| (row.score, row.display_path)));
        rows.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        rows.into_iter().map(|(score, path)| format!("{score} {path}")).collect()
    }

    /// Compares the rows of a query with the reference. `whole`: also which of
    /// several files with one name and score they are.
    fn check(store: &FileStore, text: &str, whole: bool) -> usize {
        let words: Vec<&str> = text.split_whitespace().collect();
        let query = NameQuery::new(text, &words);
        let mut rows = 0;
        for limit in [1, 12, 30, 400] {
            for typos in [false, true] {
                let wanted = reference(store, &query, limit, typos);
                let (mut found, mut wanted) = (found(store, &query, limit, typos), wanted);
                rows += found.len();
                for list in [&mut found, &mut wanted] {
                    if !whole {
                        let name_and_score = |row: &String| {
                            let (score, path) = row.split_once(' ').expect("a score");
                            format!("{score} {}", path.rsplit('\\').next().unwrap_or(path).to_lowercase())
                        };
                        *list = list.iter().map(name_and_score).collect();
                    }
                    // The order of rows with one score is checked without errors.
                    if typos {
                        list.sort();
                    }
                }
                assert_eq!(found, wanted, "{text:?}, {limit} rows, typing errors: {typos}");
            }
        }
        rows
    }

    #[test]
    fn a_search_finds_what_reading_every_name_finds() {
        let store = store();
        let mut random = Random(4_711);
        let mut queries: Vec<String> = [
            "re", "é", "rep", "report", "report.pdf", "chorme", "invocie 2026", "def def", "re report", "11 11", "a b",
            "pdf report", "x1 a", ".pdf", ".a", "файл", "na ve", "zzz", "documnets", "dcouments fnal", "repor", "hrome",
            "00ff3a", "s", "reportreportreport", "2026 invoice pdf", "rpt", "eport", "note.def",
            "rep report", "re re", "note no", "a a", "tie-", LONG_NAME,
        ]
        .map(String::from)
        .to_vec();
        for _ in 0..60 {
            let mut text: Vec<char> = name(&mut random).to_lowercase().chars().collect();
            let start = if random.below(2) == 0 { 0 } else { random.below(text.len()) };
            text.drain(..start);
            text.truncate(2 + random.below(12));
            match random.below(6) {
                0 if text.len() > 3 => {
                    text.remove(random.below(text.len()));
                }
                1 => text.insert(random.below(text.len()), 'q'),
                2 if text.len() > 3 => {
                    let at = random.below(text.len() - 1);
                    text.swap(at, at + 1);
                }
                _ => {}
            }
            queries.push(text.into_iter().collect::<String>().trim().to_owned());
        }
        let rows: usize = queries.iter().filter(|text| text.chars().count() >= 2).map(|text| check(&store, text, true)).sum();
        assert!(rows > 5_000, "the queries find something: {rows}");
        // A moved folder changes the places of what is in it. The base keeps the
        // order that it has, so of files with one name and score others can come.
        let slot = store.volume_slot("c").expect("the volume");
        store.apply(slot, &[FsChange::Upsert(node(16, ROOT, "a-longer-name".into(), true))]);
        for text in ["report", "re", "def def", "chorme", "note.def", "a b"] {
            check(&store, text, false);
        }
        store.compact().expect("a new base");
        for text in ["report", "re", "chorme", "11"] {
            check(&store, text, true);
        }
    }

    #[test]
    fn typing_errors_of_a_word() {
        let distance = |query: &str, name: &str| {
            let words: Vec<&str> = query.split_whitespace().collect();
            let query = NameQuery::new(query, &words);
            let close = Closeness::new(&query);
            close.distance(name, close.errors).ok().filter(|_| query.has_words_with_errors(name))
        };
        // One error in a word of four to seven letters: swapped, missing, too
        // many, wrong.
        for query in ["chorme", "chrme", "chroome", "chrime", "hcrome"] {
            assert_eq!(distance(query, "chrome.exe"), Some(1), "{query}");
        }
        assert_eq!(distance("chrmoo", "chrome.exe"), None, "two errors in six letters");
        // Two errors in a longer word, one in each word of two.
        assert_eq!(distance("scerenshto", "screenshot.png"), Some(2));
        assert_eq!(distance("progam fiels", "program files"), Some(2));
        assert_eq!(distance("porgma files", "program files"), None, "both errors in one short word");
        assert_eq!(distance("cta", "cat.txt"), None, "no error in three letters");
    }

    #[test]
    fn a_failed_start_rules_out_only_names_that_share_it() {
        let words = ["screenshot"];
        let query = NameQuery::new("screenshot", &words);
        let close = Closeness::new(&query);
        let mut random = Random(9);
        for _ in 0..3_000 {
            let name: String = (0..4 + random.below(10)).map(|_| random.pick(&["s", "c", "r", "e", "n", "h", "o"])).collect();
            for errors in [1, 2] {
                let Err(bytes) = close.distance(&name, errors) else { continue };
                for end in ["", "creenshot", "reenshot", "nshot"] {
                    if let Some(start) = name.get(..bytes) {
                        let other = format!("{start}{end}");
                        assert!(close.distance(&other, errors).is_err(), "{name} rules out {other}");
                    }
                }
            }
        }
    }
}
