//! What a search knows about the names before it reads them. It is made from
//! the names once, and a search reads a small part of it:
//!
//! - A table with the first name for each length and first letter. The names
//!   are sorted by length, then by text, so those names are one range.
//! - One row for each kind of letter, with one bit for each name that has it:
//!   the names that have every letter of a word are the AND of a few rows.
//! - One row for each letter at the second place, and [`GRAM_ROWS`] rows for the
//!   triples of letters, with one bit for each block of [`BLOCK_NAMES`] names.
//!   A triple has its row by a hash, so a set bit can stand for another triple;
//!   a clear bit is certain. Neighbor names have the same start, so a block has
//!   few triples.

use std::ops::Range;

use super::LEN_BUCKETS;

/// More rows, or smaller blocks, make the filter larger and a search read fewer
/// names. With half of these a typed key reads twice as many, with twice as
/// many a third less (822,000 names, 3.3 MB of rows).
const GRAM_ROWS: usize = 1024;
const DIGIT_ROWS: usize = 128;
const BLOCK_NAMES: usize = 32;
/// Rows of letters (see [`letter_of`]).
const LETTERS: usize = 36;
/// See [`group_of`].
const GROUPS: usize = 39;
const WORD: usize = u64::BITS as usize;
/// The words of a letter row that are read together.
const CHUNK: usize = 8;
const CHUNK_NAMES: usize = CHUNK * WORD;

/// The kind of a byte: a letter, a digit, a point, a separator, a part of a
/// letter outside ASCII, or anything else.
const fn kind_of(byte: u8) -> usize {
    match byte {
        b'a'..=b'z' => (byte - b'a') as usize,
        b'0'..=b'9' => 26,
        b'.' => 27,
        b'_' | b'-' | b' ' => 28,
        0x80..=0xff => 29,
        _ => 30,
    }
}

/// The kinds of the bytes of `text`, one bit each.
pub(super) fn char_mask(text: &str) -> u32 {
    text.bytes().fold(0, |kinds, byte| kinds | 1 << kind_of(byte))
}

/// The row of a byte: a letter or a digit has its own, but for the rare ones.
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

/// The rows of the bytes of `text`, one bit each.
pub(super) fn letters_in(text: &str) -> u64 {
    text.bytes().fold(0, |letters, byte| letters | 1 << letter_of(byte))
}

/// The rows of the letters that `text` has more than `times`.
pub(super) fn letters_more_than(times: usize, text: &str) -> u64 {
    // A letter outside ASCII is several bytes, but one letter.
    let count = |row: usize| text.bytes().filter(|&byte| byte & 0xc0 != 0x80 && letter_of(byte) == row).count();
    (0..LETTERS).filter(|&row| count(row) > times).fold(0, |letters, row| letters | 1 << row)
}

/// The digits and letters one by one, and the characters before, between and
/// behind them as one group each: a higher group sorts behind a lower one.
fn group_of(letter: char) -> usize {
    match letter {
        ..'0' => 0,
        '0'..='9' => letter as usize - '0' as usize + 1,
        '9'..'a' => 11,
        'a'..='z' => letter as usize - 'a' as usize + 12,
        _ => 38,
    }
}

fn hash_row(key: usize, rows: usize) -> usize {
    ((key as u32).wrapping_mul(0x9e37_79b1) >> 12) as usize % rows
}

/// A triple with a digit has its own part of the rows, by its exact bytes: long
/// hexadecimal names have most of them, and would fill the rows of the words.
fn gram_row(gram: &[u8]) -> usize {
    let word_rows = GRAM_ROWS - DIGIT_ROWS;
    if gram.iter().any(u8::is_ascii_digit) {
        return word_rows + hash_row(gram.iter().fold(0, |key, &byte| key << 8 | usize::from(byte)), DIGIT_ROWS);
    }
    hash_row(gram.iter().fold(0, |key, &byte| key << 5 | kind_of(byte)), word_rows)
}

fn grams_in(text: &str) -> impl Iterator<Item = usize> + '_ {
    text.as_bytes().windows(3).map(gram_row)
}

/// The row of the names that end with `text`: a triple that no name has.
fn end_row(text: &str) -> Option<usize> {
    let &[before, last] = text.as_bytes().last_chunk()?;
    Some(gram_row(&[before, last, 0]))
}

/// Where the parts of a filter are, in words.
#[derive(Clone, Copy)]
struct Layout {
    /// The size of a row with one bit a name, and of one with one bit a block.
    letter_row: usize,
    block_row: usize,
    letters: usize,
    seconds: usize,
    grams: usize,
    end: usize,
}

impl Layout {
    fn of(names: usize) -> Self {
        let letter_row = names.div_ceil(CHUNK_NAMES) * CHUNK;
        let block_row = letter_row.div_ceil(BLOCK_NAMES);
        // The table has two numbers in a word.
        let letters = (LEN_BUCKETS * GROUPS).div_ceil(2);
        let seconds = letters + LETTERS * letter_row;
        let grams = seconds + GROUPS * block_row;
        Self { letter_row, block_row, letters, seconds, grams, end: grams + GRAM_ROWS * block_row }
    }
}

/// Makes the filter of a name pool from its names in id order.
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
        let id = self.next;
        self.next += 1;
        let mut rows = letters_in(name);
        while rows != 0 {
            let row = rows.trailing_zeros() as usize;
            rows &= rows - 1;
            self.words[layout.letters + row * layout.letter_row + id / WORD] |= 1 << (id % WORD);
        }
        let mut letters = name.chars();
        let first = letters.next().map_or(0, group_of);
        self.counts[name.len().min(LEN_BUCKETS - 1) * GROUPS + first] += 1;
        let second = letters.next().map(|letter| layout.seconds + group_of(letter) * layout.block_row);
        let grams = grams_in(name).chain(end_row(name)).map(|row| layout.grams + row * layout.block_row);
        let block = id / BLOCK_NAMES;
        for row in grams.chain(second) {
            self.words[row + block / WORD] |= 1 << (block % WORD);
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

/// The filter of a name pool.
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

    /// `None` when `words` is not the filter of `names` names.
    pub(super) fn new(words: &'a [u64], names: usize) -> Option<Self> {
        let layout = Layout::of(names);
        (words.len() == layout.end).then_some(Self { words, layout })
    }

    fn block_row(&self, from: usize, row: usize) -> &'a [u64] {
        &self.words[from + row * self.layout.block_row..][..self.layout.block_row]
    }

    fn first_name(&self, len: usize, group: usize) -> usize {
        let at = len * GROUPS + group;
        (self.words[at / 2] >> (at % 2 * 32)) as u32 as usize
    }
}

/// The names that a search has to read. Each condition makes them fewer.
/// Without a filter, all names stay.
#[derive(Clone)]
pub(super) struct Candidates<'a> {
    filter: Option<NameFilter<'a>>,
    first: Option<usize>,
    letters: Vec<&'a [u64]>,
    most_letters: Vec<&'a [u64]>,
    missing: usize,
    blocks: Option<Vec<u64>>,
}

impl<'a> Candidates<'a> {
    pub(super) fn all(filter: Option<NameFilter<'a>>) -> Self {
        Self { filter, first: None, letters: Vec::new(), most_letters: Vec::new(), missing: 0, blocks: None }
    }

    /// The names with all of `letters` (see [`letters_in`]).
    pub(super) fn with_letters(mut self, letters: u64) -> Self {
        self.letters.extend(self.letter_rows(letters));
        self
    }

    /// The names with all of `letters` but for `missing` of them, two at most.
    pub(super) fn with_most_letters(mut self, letters: u64, missing: usize) -> Self {
        self.most_letters = self.letter_rows(letters);
        self.missing = missing;
        self
    }

    fn letter_rows(&self, letters: u64) -> Vec<&'a [u64]> {
        let Some(NameFilter { words, layout }) = self.filter else { return Vec::new() };
        (0..LETTERS)
            .filter(|row| letters >> row & 1 == 1)
            .map(|row| &words[layout.letters + row * layout.letter_row..][..layout.letter_row])
            .collect()
    }

    /// The names of the blocks in `row`.
    fn in_blocks(mut self, row: &[u64]) -> Self {
        match &mut self.blocks {
            Some(blocks) => blocks.iter_mut().zip(row).for_each(|(block, row)| *block &= row),
            None => self.blocks = Some(row.to_vec()),
        }
        self
    }

    fn with_grams(self, rows: impl Iterator<Item = usize>) -> Self {
        let Some(filter) = self.filter else { return self };
        rows.fold(self, |names, row| names.in_blocks(filter.block_row(filter.layout.grams, row)))
    }

    /// The names that contain `text`.
    pub(super) fn containing(self, text: &str) -> Self {
        self.with_grams(grams_in(text))
    }

    pub(super) fn starting(mut self, start: &str) -> Self {
        let mut letters = start.chars();
        self.first = letters.next().map(group_of);
        let second = letters.next();
        let names = self.with_grams(grams_in(start));
        if let Some(second) = second { names.with_second(second) } else { names }
    }

    pub(super) fn ending(self, end: &str) -> Self {
        self.with_grams(grams_in(end).chain(end_row(end)))
    }

    /// The names with `second` as their second character.
    pub(super) fn with_second(self, second: char) -> Self {
        let Some(filter) = self.filter else { return self };
        self.in_blocks(filter.block_row(filter.layout.seconds, group_of(second)))
    }

    /// The names with `word` behind a separator.
    pub(super) fn with_word(self, word: &str) -> Self {
        let [first, second, ..] = *word.as_bytes() else { return self };
        self.with_one_of(b".-_ ".iter().map(|&separator| [separator, first, second]))
    }

    /// The names that contain one of `grams`.
    pub(super) fn with_one_of(self, grams: impl Iterator<Item = [u8; 3]>) -> Self {
        let Some(filter) = self.filter else { return self };
        let mut either = vec![0; filter.layout.block_row];
        for gram in grams {
            let row = filter.block_row(filter.layout.grams, gram_row(&gram));
            either.iter_mut().zip(row).for_each(|(either, row)| *either |= row);
        }
        self.in_blocks(&either)
    }

    /// The candidates of the names from `chunk * CHUNK_NAMES` on.
    fn chunk(&self, chunk: usize) -> [u64; CHUNK] {
        let mut names = [u64::MAX; CHUNK];
        if let Some(blocks) = &self.blocks {
            for (at, bits) in names.iter_mut().enumerate() {
                *bits = block_bits(blocks, chunk * CHUNK + at);
            }
            if names == [0; CHUNK] {
                return names;
            }
        }
        fn part(row: &[u64], chunk: usize) -> &[u64] {
            &row[chunk * CHUNK..][..CHUNK]
        }
        for row in &self.letters {
            names.iter_mut().zip(part(row, chunk)).for_each(|(name, row)| *name &= row);
        }
        if self.most_letters.is_empty() {
            return names;
        }
        // The names that miss at least one, two, three of the letters.
        let mut lacks = [[0u64; CHUNK]; 3];
        for row in &self.most_letters {
            for (at, row) in part(row, chunk).iter().enumerate() {
                lacks[2][at] |= lacks[1][at] & !row;
                lacks[1][at] |= lacks[0][at] & !row;
                lacks[0][at] |= !row;
            }
        }
        let too_many = &lacks[self.missing.min(2)];
        names.iter_mut().zip(too_many).for_each(|(name, lacks)| *name &= !lacks);
        names
    }

    /// The part of `bucket`, the names of `len` bytes, with the first letter.
    pub(super) fn within(&self, len: usize, bucket: Range<usize>) -> Range<usize> {
        let (Some(filter), Some(group)) = (self.filter, self.first) else { return bucket };
        let end = if group + 1 < GROUPS { filter.first_name(len, group + 1) } else { bucket.end };
        filter.first_name(len, group).max(bucket.start)..end.min(bucket.end)
    }

    /// Calls `visit` with each candidate of `range` in ascending order, until
    /// it returns false.
    pub(super) fn each(&self, range: Range<usize>, mut visit: impl FnMut(usize) -> bool) {
        if range.is_empty() {
            return;
        }
        for chunk in range.start / CHUNK_NAMES..range.end.div_ceil(CHUNK_NAMES) {
            for (at, mut bits) in self.chunk(chunk).into_iter().enumerate() {
                let first = chunk * CHUNK_NAMES + at * WORD;
                while bits != 0 {
                    let name = first + bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    if name >= range.end {
                        return;
                    }
                    if name >= range.start && !visit(name) {
                        return;
                    }
                }
            }
        }
    }

    /// The names from the first candidate of `range` to the end of its block.
    pub(super) fn first_block(&self, range: Range<usize>) -> Option<Range<usize>> {
        let mut found = None;
        let end = range.end;
        self.each(range, |name| {
            found = Some(name);
            false
        });
        found.map(|name| name..((name / BLOCK_NAMES + 1) * BLOCK_NAMES).min(end))
    }
}

/// The part of `blocks` for the 64 names of a letter-row word: two blocks.
#[inline]
fn block_bits(blocks: &[u64], word: usize) -> u64 {
    const { assert!(BLOCK_NAMES * 2 == WORD) };
    const NAMES: [u64; 4] = [0, u32::MAX as u64, !(u32::MAX as u64), u64::MAX];
    NAMES[(blocks[word / BLOCK_NAMES] >> (word % BLOCK_NAMES * 2)) as usize & 3]
}
