//! What a search knows about the base names before it reads them. It is made
//! from the names once and stored with them:
//!
//! - The first name for each length and first letter. The names are sorted by
//!   length, then by text, so the names with a first letter are one range.
//! - One row for each letter, with one bit for each name: it has the letter. The
//!   names that have all letters of a word are the AND of a few rows.
//! - One row for each second letter, and [`TRIPLE_ROWS`] rows for the triples of
//!   letters, with one bit for each block of [`BLOCK_NAMES`] names. The row of a
//!   triple is a hash of it, so a set bit can stand for another triple. A clear
//!   bit is certain. The names of a block start alike, so they have few triples.
//!
//! A search reads the rows of its letters only: some ten KB for most keys.

use std::ops::Range;

use super::LEN_BUCKETS;

/// More rows, or smaller blocks, make the filter larger and leave a search fewer
/// names to read. Measured with 822,000 names, for typed words and in all: 1,024
/// rows cost a third more time and save 1.6 MB; twice as many save a tenth and
/// cost 5 MB.
const TRIPLE_ROWS: usize = 1536;
/// The part of the rows for triples with a digit.
const DIGIT_ROWS: usize = 256;
const BLOCK_NAMES: usize = 32;
const WORD_BITS: usize = u64::BITS as usize;
/// The words of a letter row that are read together.
const CHUNK: usize = 8;
const CHUNK_NAMES: usize = CHUNK * WORD_BITS;

/// The kinds of bytes that the triples and the masks of added names tell apart:
/// letters, digits, the point, separators, letters outside ASCII, the rest.
const fn kind_of(byte: u8) -> u8 {
    match byte {
        b'a'..=b'z' => byte - b'a',
        b'0'..=b'9' => 26,
        b'.' => 27,
        b'_' | b'-' | b' ' => 28,
        0x80..=0xff => 29,
        _ => 30,
    }
}

/// The kinds of the bytes of `text`, one bit each.
pub(super) fn char_mask(text: &str) -> u32 {
    text.bytes().fold(0, |mask, byte| mask | 1 << kind_of(byte))
}

const LETTERS: usize = 36;

/// The row of a byte. Rare letters share one.
const fn letter_of(byte: u8) -> usize {
    match byte {
        b'j' | b'q' | b'x' | b'z' => 0,
        b'k' | b'w' => 1,
        b'a'..=b'i' => 2 + (byte - b'a') as usize,
        b'l'..=b'p' => 11 + (byte - b'l') as usize,
        b'r'..=b'v' => 16 + (byte - b'r') as usize,
        b'y' => 21,
        b'0'..=b'9' => 22 + (byte - b'0') as usize,
        b'.' => 32,
        b'_' | b'-' | b' ' => 33,
        0x80..=0xff => 34,
        _ => 35,
    }
}

/// The letter rows of `text`, one bit each.
pub(super) fn letters_in(text: &str) -> u64 {
    text.bytes().fold(0, |letters, byte| letters | 1 << letter_of(byte))
}

/// The rows of the letters that `text` has more than `times`.
pub(super) fn letters_more_than(times: usize, text: &str) -> u64 {
    let first_bytes = || text.char_indices().map(|(at, _)| text.as_bytes()[at]);
    let count = |row: usize| first_bytes().filter(|&byte| letter_of(byte) == row).count();
    (0..LETTERS).filter(|&row| count(row) > times).fold(0, |letters, row| letters | 1 << row)
}

const GROUPS: usize = 39;

/// Digits and letters one by one, and the characters before, between and behind
/// them as one group each. A higher group sorts behind a lower one.
fn group_of(letter: char) -> usize {
    match letter {
        ..='/' => 0,
        '0'..='9' => letter as usize - '0' as usize + 1,
        ':'..='`' => 11,
        'a'..='z' => letter as usize - 'a' as usize + 12,
        _ => 38,
    }
}

/// The row of a triple. A long hexadecimal name has most triples with a digit:
/// they have their own rows, by their exact bytes, and leave the others alone.
fn triple_row(triple: [u8; 3]) -> usize {
    let hash = |bits: u32, codes: [u8; 3], rows: usize| {
        let key = codes.iter().fold(0u32, |key, &code| key << bits | u32::from(code));
        (key.wrapping_mul(0x9e37_79b1) >> 12) as usize % rows
    };
    if triple.iter().any(u8::is_ascii_digit) {
        TRIPLE_ROWS - DIGIT_ROWS + hash(8, triple, DIGIT_ROWS)
    } else {
        hash(5, triple.map(kind_of), TRIPLE_ROWS - DIGIT_ROWS)
    }
}

fn triples_in(text: &str) -> impl Iterator<Item = usize> + '_ {
    text.as_bytes().windows(3).filter_map(|triple| triple.first_chunk().copied()).map(triple_row)
}

/// The row of the names that end with the last two bytes of `text`. No name has
/// a zero byte.
fn end_row(text: &str) -> Option<usize> {
    let &[before, last] = text.as_bytes().last_chunk()?;
    Some(triple_row([before, last, 0]))
}

/// Where the parts of a filter are, in words.
#[derive(Clone, Copy)]
struct Layout {
    /// The size of a row with one bit a name, and with one bit a block.
    name_row: usize,
    block_row: usize,
    letters: usize,
    seconds: usize,
    triples: usize,
    end: usize,
}

impl Layout {
    fn of(names: usize) -> Self {
        let name_row = names.div_ceil(CHUNK_NAMES) * CHUNK;
        let block_row = name_row.div_ceil(BLOCK_NAMES);
        // The table of first names has two numbers in a word.
        let letters = (LEN_BUCKETS * GROUPS).div_ceil(2);
        let seconds = letters + LETTERS * name_row;
        let triples = seconds + GROUPS * block_row;
        Self { name_row, block_row, letters, seconds, triples, end: triples + TRIPLE_ROWS * block_row }
    }
}

/// Makes a filter from the names, in the order of their numbers.
pub(super) struct NameFilterBuilder {
    layout: Layout,
    next: usize,
    words: Vec<u64>,
    /// The names of each length and first group.
    counts: Vec<u32>,
}

impl NameFilterBuilder {
    pub(super) fn push(&mut self, name: &str) {
        let layout = self.layout;
        let number = self.next;
        self.next += 1;
        let mut letters = letters_in(name);
        while letters != 0 {
            let row = letters.trailing_zeros() as usize;
            letters &= letters - 1;
            self.words[layout.letters + row * layout.name_row + number / WORD_BITS] |= 1 << (number % WORD_BITS);
        }
        let mut chars = name.chars();
        let first = chars.next().map_or(0, group_of);
        self.counts[name.len().min(LEN_BUCKETS - 1) * GROUPS + first] += 1;
        let second = chars.next().map(|letter| layout.seconds + group_of(letter) * layout.block_row);
        let triples = triples_in(name).chain(end_row(name)).map(|row| layout.triples + row * layout.block_row);
        let block = number / BLOCK_NAMES;
        for row in triples.chain(second) {
            self.words[row + block / WORD_BITS] |= 1 << (block % WORD_BITS);
        }
    }

    pub(super) fn finish(mut self) -> Vec<u64> {
        let mut first = 0;
        for (at, count) in self.counts.iter().enumerate() {
            self.words[at / 2] |= first << (at % 2 * 32);
            first += u64::from(*count);
        }
        self.words
    }
}

#[derive(Clone, Copy)]
pub(super) struct NameFilter<'a> {
    words: &'a [u64],
    layout: Layout,
}

impl<'a> NameFilter<'a> {
    pub(super) fn builder(names: usize) -> NameFilterBuilder {
        let layout = Layout::of(names);
        NameFilterBuilder { layout, next: 0, words: vec![0; layout.end], counts: vec![0; LEN_BUCKETS * GROUPS] }
    }

    /// `words` has the size of a filter for `names` names. All reads stay in
    /// bounds then, whatever the words are.
    pub(super) fn fits(words: &[u64], names: usize) -> bool {
        words.len() == Layout::of(names).end
    }

    /// `words` has to fit.
    pub(super) fn new(words: &'a [u64], names: usize) -> Self {
        Self { words, layout: Layout::of(names) }
    }

    fn letter_row(&self, row: usize) -> &'a [u64] {
        &self.words[self.layout.letters + row * self.layout.name_row..][..self.layout.name_row]
    }

    fn block_row(&self, start: usize, row: usize) -> &'a [u64] {
        &self.words[start + row * self.layout.block_row..][..self.layout.block_row]
    }

    fn first_name(&self, len: usize, group: usize) -> usize {
        let at = len * GROUPS + group;
        (self.words[at / 2] >> (at % 2 * 32)) as u32 as usize
    }
}

/// The names that a search has to read. Each condition leaves fewer. A name that
/// meets the conditions is always a candidate, others can be.
#[derive(Clone)]
pub(super) struct Candidates<'a> {
    filter: NameFilter<'a>,
    first: Option<usize>,
    letters: Vec<&'a [u64]>,
    /// All of these but for `missing`.
    most_letters: Vec<&'a [u64]>,
    missing: usize,
    blocks: Option<Vec<u64>>,
}

impl<'a> Candidates<'a> {
    pub(super) fn all(filter: NameFilter<'a>) -> Self {
        Self { filter, first: None, letters: Vec::new(), most_letters: Vec::new(), missing: 0, blocks: None }
    }

    fn rows_of(&self, letters: u64) -> impl Iterator<Item = &'a [u64]> + use<'a> {
        let filter = self.filter;
        (0..LETTERS).filter(move |row| letters >> row & 1 == 1).map(move |row| filter.letter_row(row))
    }

    /// The names with all of `letters` (see [`letters_in`]).
    pub(super) fn with_letters(mut self, letters: u64) -> Self {
        self.letters.extend(self.rows_of(letters));
        self
    }

    /// The names with all of `letters` but for `missing` of them, two at most.
    pub(super) fn with_most_letters(mut self, letters: u64, missing: usize) -> Self {
        self.most_letters = self.rows_of(letters).collect();
        self.missing = missing;
        self
    }

    /// The names of the blocks in `row`.
    fn in_blocks(mut self, row: &[u64]) -> Self {
        match &mut self.blocks {
            Some(blocks) => blocks.iter_mut().zip(row).for_each(|(block, row)| *block &= row),
            None => self.blocks = Some(row.to_vec()),
        }
        self
    }

    fn with_triples(self, mut rows: impl Iterator<Item = usize>) -> Self {
        let filter = self.filter;
        rows.by_ref().fold(self, |names, row| names.in_blocks(filter.block_row(filter.layout.triples, row)))
    }

    pub(super) fn containing(self, text: &str) -> Self {
        self.with_triples(triples_in(text))
    }

    pub(super) fn containing_one_of(self, triples: impl Iterator<Item = [u8; 3]>) -> Self {
        let filter = self.filter;
        let mut either = vec![0; filter.layout.block_row];
        for triple in triples {
            let row = filter.block_row(filter.layout.triples, triple_row(triple));
            either.iter_mut().zip(row).for_each(|(either, row)| *either |= row);
        }
        self.in_blocks(&either)
    }

    /// The names with `word` behind a separator.
    pub(super) fn with_word(self, word: &str) -> Self {
        let Some(&[first, second]) = word.as_bytes().first_chunk() else { return self };
        self.containing_one_of(b".-_ ".iter().map(|&separator| [separator, first, second]))
    }

    pub(super) fn starting(mut self, start: &str) -> Self {
        let mut letters = start.chars();
        if let Some(first) = letters.next() {
            self.first = Some(group_of(first));
        }
        let names = self.containing(start);
        match letters.next() {
            Some(second) => names.with_second(second),
            None => names,
        }
    }

    pub(super) fn ending(self, end: &str) -> Self {
        self.with_triples(triples_in(end).chain(end_row(end)))
    }

    /// The names with `second` as their second character.
    pub(super) fn with_second(self, second: char) -> Self {
        let row = self.filter.block_row(self.filter.layout.seconds, group_of(second));
        self.in_blocks(row)
    }

    /// The part of `bucket`, the names of `len` bytes, that can have candidates.
    pub(super) fn within(&self, len: usize, bucket: Range<usize>) -> Range<usize> {
        let Some(group) = self.first else { return bucket };
        let end = if group + 1 < GROUPS { self.filter.first_name(len, group + 1) } else { bucket.end };
        self.filter.first_name(len, group).max(bucket.start)..end.min(bucket.end)
    }

    /// One bit for each name from `chunk * CHUNK_NAMES` on: it is a candidate.
    fn chunk(&self, chunk: usize) -> [u64; CHUNK] {
        let part = |row: &'a [u64]| row[chunk * CHUNK..][..CHUNK].iter();
        let mut names = [u64::MAX; CHUNK];
        if let Some(blocks) = &self.blocks {
            for (at, names) in names.iter_mut().enumerate() {
                *names = names_in(blocks, chunk * CHUNK + at);
            }
            if names == [0; CHUNK] {
                return names;
            }
        }
        for &row in &self.letters {
            names.iter_mut().zip(part(row)).for_each(|(names, row)| *names &= row);
        }
        if self.most_letters.is_empty() {
            return names;
        }
        // The names that lack at least one, two, three of the letters.
        let mut lacking = [[0u64; CHUNK]; 3];
        for &row in &self.most_letters {
            for (at, row) in part(row).enumerate() {
                lacking[2][at] |= lacking[1][at] & !row;
                lacking[1][at] |= lacking[0][at] & !row;
                lacking[0][at] |= !row;
            }
        }
        let too_many = &lacking[self.missing.min(2)];
        names.iter_mut().zip(too_many).for_each(|(names, lacking)| *names &= !lacking);
        names
    }

    /// Calls `visit` with each candidate of `range` in ascending order, until it
    /// returns false.
    pub(super) fn each(&self, range: Range<usize>, mut visit: impl FnMut(usize) -> bool) {
        if range.is_empty() {
            return;
        }
        for chunk in range.start / CHUNK_NAMES..range.end.div_ceil(CHUNK_NAMES) {
            for (at, mut names) in self.chunk(chunk).into_iter().enumerate() {
                let first = chunk * CHUNK_NAMES + at * WORD_BITS;
                while names != 0 {
                    let name = first + names.trailing_zeros() as usize;
                    names &= names - 1;
                    if name >= range.end || (name >= range.start && !visit(name)) {
                        return;
                    }
                }
            }
        }
    }
}

/// The part of `blocks` for the names of word `word` in a letter row: two blocks.
#[inline]
fn names_in(blocks: &[u64], word: usize) -> u64 {
    const { assert!(BLOCK_NAMES * 2 == WORD_BITS) };
    const NAMES: [u64; 4] = [0, u32::MAX as u64, !(u32::MAX as u64), u64::MAX];
    NAMES[(blocks[word / BLOCK_NAMES] >> (word % BLOCK_NAMES * 2)) as usize & 3]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Names in the order of a base, with neighbors, digits and other scripts.
    fn names() -> Vec<String> {
        let mut names: Vec<String> = (0..1_500u32)
            .flat_map(|n| {
                let hash = n.wrapping_mul(0x9e37_79b1);
                [format!("{hash:08x}.o"), format!("report-{n}.pdf"), format!("{}zx", hash % 97), format!("mod{}.rs", n % 700)]
            })
            .chain(["a", "é", "éa", "ab", "naïve café.txt", "файл.txt", "~x", "[id].tsx", ".gitignore"].map(String::from))
            .chain(["long".repeat(80)])
            .collect();
        names.sort_unstable_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        names.dedup();
        names
    }

    fn filter_of(names: &[String]) -> Vec<u64> {
        let mut builder = NameFilter::builder(names.len());
        names.iter().for_each(|name| builder.push(name));
        builder.finish()
    }

    /// Every name for which `wanted` holds is a candidate. Returns the number of
    /// candidates.
    fn check(names: &[String], candidates: &Candidates<'_>, wanted: impl Fn(&str) -> bool) -> usize {
        let mut found = vec![false; names.len()];
        for len in 0..LEN_BUCKETS {
            let is_len = |name: &String| name.len().min(LEN_BUCKETS - 1) == len;
            let start = names.iter().position(is_len).unwrap_or(0);
            let bucket = start..start + names.iter().filter(|name| is_len(name)).count();
            candidates.each(candidates.within(len, bucket), |name| {
                assert!(!std::mem::replace(&mut found[name], true), "{name} comes twice");
                true
            });
        }
        for (name, found) in names.iter().zip(&found) {
            assert!(*found || !wanted(name), "{name} is not a candidate");
        }
        found.iter().filter(|found| **found).count()
    }

    #[test]
    fn no_name_that_meets_the_conditions_is_left_out() {
        let names = names();
        let words = filter_of(&names);
        assert!(NameFilter::fits(&words, names.len()));
        assert!(!NameFilter::fits(&words, names.len() + CHUNK_NAMES));
        let all = || Candidates::all(NameFilter::new(&words, names.len()));
        assert_eq!(check(&names, &all(), |_| true), names.len());
        for text in ["report", "rep", "re", "r", "12", "9e", ".pdf", "é", "éa", "ïve", "файл", "[i", "~", "zx", "long", "mod6"] {
            check(&names, &all().containing(text), |name| name.contains(text));
            check(&names, &all().starting(text), |name| name.starts_with(text));
            check(&names, &all().ending(text), |name| name.ends_with(text));
            check(&names, &all().with_word(text), |name| [".", "-", "_", " "].iter().any(|s| name.contains(&format!("{s}{text}"))));
            let letters = letters_in(text);
            check(&names, &all().with_letters(letters), |name| text.chars().all(|letter| name.contains(letter)));
            for missing in [1, 2] {
                check(&names, &all().with_most_letters(letters, missing), |name| {
                    (letters & !letters_in(name)).count_ones() as usize <= missing
                });
            }
            let second = text.chars().next().expect("a letter");
            check(&names, &all().with_second(second), |name| name.chars().nth(1) == Some(second));
        }
        let either = || [*b"mod", *b"zx.", *b"7.r"].into_iter();
        check(&names, &all().containing_one_of(either()), |name| ["mod", "zx.", "7.r"].iter().any(|text| name.contains(text)));
    }

    #[test]
    fn a_word_leaves_few_names() {
        let names = names();
        let words = filter_of(&names);
        let all = || Candidates::all(NameFilter::new(&words, names.len()));
        let report = names.iter().filter(|name| name.contains("report")).count();
        assert!(check(&names, &all().containing("report"), |_| false) < report + 200);
        assert_eq!(check(&names, &all().containing("qqq").with_letters(letters_in("qqq")), |_| false), 0);
        // The first letter is exact.
        let first_r = names.iter().filter(|name| name.starts_with('r')).count();
        assert_eq!(check(&names, &all().starting("r"), |_| false), first_r);
    }

    #[test]
    fn letters_that_a_word_has_more_often() {
        assert_eq!(letters_more_than(1, "2026"), letters_in("2"));
        assert_eq!(letters_more_than(0, "abc"), letters_in("abc"));
        assert_eq!(letters_more_than(1, "é"), 0, "two bytes are one letter");
    }

    #[test]
    fn damaged_words_never_panic() {
        let names = names();
        let good = filter_of(&names);
        for seed in 1..60u64 {
            let bad: Vec<u64> =
                good.iter().enumerate().map(|(at, word)| word ^ (at as u64 * seed).wrapping_mul(0x9e37_79b9_7f4a_7c15)).collect();
            let candidates = Candidates::all(NameFilter::new(&bad, names.len())).starting("re").with_letters(letters_in("re"));
            for len in 0..LEN_BUCKETS {
                candidates.each(candidates.within(len, 40..names.len()), |name| (40..names.len()).contains(&name));
            }
        }
    }
}
