//! In-process scorer of Phase 1 and of the palette's section order.
//!
//! One scale for every section, so that an app, a setting, and a window
//! compare. The highest rule that holds gives the score:
//!
//! | Score | A title that |
//! |---|---|
//! | 1000 | is the query |
//! | 990 | is the query, apart from separators ("wifi", "Wi-Fi") |
//! | 960, 920 | starts with the query (a whole word, a part of one) |
//! | 940 | has the query as a word, and as a whole keyword ("code") |
//! | 910, 900 | starts with the query, apart from separators ("7zip") |
//! | 890, 865 | has the query as its initials (all of them, the first ones) |
//! | 880, 860 | has a later word that starts with the query |
//! | 870, 855 | the same, apart from separators |
//! | 865 | is the words of the query in another order |
//! | 850 to 855 | has a word start for each word of the query, in any order |
//! | 850, 790 | has word starts that make up the query ("vscode"); 790 with a word left out or a part of a word at the end |
//! | 809 to 849 | is the query with a typing error (only [`Query::typo_score`]) |
//! | 800 to 805 | has each word of the query, some of them inside a word |
//! | 750 | has the query inside a word |
//! | 510 to 575 | the same, for a part of the title |
//! | 400 to 490 | has the letters of the query close together ("pwsh") |
//!
//! A whole keyword scores 899 and part of one less: never above a title that
//! starts with the query.

/// The best score of a keyword hit. A title that starts with the query scores
/// 900 and up, so a keyword never ranks an entry above the entry that has the
/// query as the start of its name ("disk" listed Resource Monitor, keyword
/// "disk", above Disk Cleanup and Disk Management).
pub const KEYWORD_CAP: i32 = 899;

/// A title that is the query.
pub const EXACT: i32 = 1_000;
const EXACT_SQUASHED: i32 = 990;
const PREFIX_WORD: i32 = 960;
/// A whole keyword that the title repeats as a word: "code" is how people name
/// Visual Studio Code, so it stands above Codex, which only starts with it.
const ALIAS_IN_TITLE: i32 = 940;
const PREFIX: i32 = 920;
const PREFIX_SQUASHED: i32 = 900;
const INITIALS: i32 = 890;
const WORD: i32 = 880;
const INITIALS_START: i32 = 865;
const WORD_START: i32 = 860;
const WORD_SQUASHED: i32 = 855;
const ALL_WORD_STARTS: i32 = 850;
/// Every score from here up means that the query names a word of the entry.
pub const WORD_MATCH: i32 = ALL_WORD_STARTS;
const WORD_CHAIN: i32 = 850;
const ALL_WORDS: i32 = 800;
const WORD_CHAIN_LOOSE: i32 = 790;
const INSIDE_WORD: i32 = 750;
/// Weak, but the best of the weak: every word of the title is there.
const WHOLE_TYPO: i32 = 849;
const TYPO: i32 = 600;
const SCATTERED: i32 = 500;

const KEYWORD_START: i32 = 850;
const KEYWORD_WORD: i32 = 780;

/// More words than this in one title add nothing to a match.
const MAX_WORDS: usize = 24;
/// The longest title or query that the typo pass compares, in bytes.
const MAX_TYPO_BYTES: usize = 24;

/// How good a match is, for decisions that must not turn on a few points: the
/// order of sections, and the launch count, which orders apps of one class.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchClass {
    /// Scattered letters, or a typing error.
    Guess,
    /// Inside a word, part of a keyword, or a chain of word starts.
    Weak,
    /// The start of a word, initials, or a whole keyword.
    Word,
    /// The start of the title.
    Start,
    /// The whole title.
    Whole,
}

impl MatchClass {
    pub fn of(score: i32) -> Self {
        match score {
            EXACT_SQUASHED.. => Self::Whole,
            PREFIX_SQUASHED.. => Self::Start,
            ALL_WORD_STARTS.. => Self::Word,
            700.. => Self::Weak,
            _ => Self::Guess,
        }
    }
}

/// A query prepared once for one keystroke: phase 1 scores it against every
/// title and keyword of the app, tool, setting, and action indexes (about
/// 11,000 targets), so nothing here is computed again for each target.
pub struct Query {
    pub(super) lower: String,
    /// The query without separators: "7-zip" and "7 zip" are "7zip". Empty
    /// when the query has other symbols ("c++"), which must count.
    pub(super) squashed: Vec<u8>,
    /// The letters of the query, as `letter_mask`.
    letters: u32,
    /// The words of the query, without separators.
    pub(super) words: Vec<Vec<u8>>,
}

pub fn score_with_keywords(query: &str, title: &str, keywords: &[&str]) -> Option<i32> {
    Query::new(query).score_with_keywords(title, keywords)
}

/// Where a title has the query, apart from separators.
struct Found {
    /// The separators are the same too.
    literal: bool,
    whole_word: bool,
}

impl Query {
    pub fn new(query: &str) -> Self {
        let lower = query.trim().to_lowercase();
        let plain = lower.bytes().all(|byte| is_letter(byte) || is_separator(byte));
        let letters = |text: &str| text.bytes().filter(|byte| is_letter(*byte)).collect::<Vec<u8>>();
        let squashed = if plain { letters(&lower) } else { Vec::new() };
        let words = if plain {
            lower.split_whitespace().map(letters).filter(|word| !word.is_empty()).collect()
        } else {
            Vec::new()
        };
        Self { letters: letter_mask(lower.bytes().filter(|byte| !plain || is_letter(*byte))), lower, squashed, words }
    }

    /// The score of a title, by the table at the top of this file. Case does
    /// not count.
    pub fn score(&self, title: &str) -> Option<i32> {
        with_scored_text(title, |text| self.score_title(text))
    }

    /// `score` plus the keywords (see [`KEYWORD_CAP`]).
    pub fn score_with_keywords<S: AsRef<str>>(
        &self,
        title: &str,
        keywords: impl IntoIterator<Item = S>,
    ) -> Option<i32> {
        let mut best = self.score(title);
        if best.is_some_and(|score| score >= PREFIX) {
            return best;
        }
        for keyword in keywords {
            let Some(mut score) = self.keyword_score(keyword.as_ref()) else {
                continue;
            };
            if score == KEYWORD_CAP && matches!(best, Some(WORD)) {
                score = ALIAS_IN_TITLE;
            }
            if best.is_none_or(|current| score > current) {
                best = Some(score);
            }
            if score >= KEYWORD_CAP {
                break;
            }
        }
        best
    }

    /// The score of a keyword, of other text that is no title (the title of an
    /// open window): literal matches at word starts only. Keyword lists are
    /// long, and a looser match in one means nothing ("ethernet" was in
    /// "access the internet").
    pub fn keyword_score(&self, keyword: &str) -> Option<i32> {
        // One letter is the start of a keyword of almost every entry.
        if self.lower.len() < 2 || self.lower.len() > keyword.len() + 1 {
            return None;
        }
        with_scored_text(keyword, |text| self.score_keyword(text))
    }

    /// The best `keyword_score` of a text with one keyword a line, or the first
    /// one that is `enough`.
    pub fn best_keyword(&self, lines: &str, enough: i32) -> Option<i32> {
        let text = lines.as_bytes();
        let pair = match self.words.first().map(Vec::as_slice) {
            Some([first, second, ..]) if first.is_ascii() && second.is_ascii() && lines.is_ascii() => [*first, *second],
            _ => return lines.lines().filter_map(|line| self.keyword_score(line)).max(),
        };
        // A match starts with the first two letters of the query, at most with
        // separators between them (all but "_" sort before "0"). Few blocks
        // have that pair, and the test of a block compiles to vector code.
        let is_pair = |at: usize| {
            (text[at] | 0x20 == pair[0]) & ((text[at + 1] | 0x20 == pair[1]) | (text[at + 1] < b'0'))
        };
        const BLOCK: usize = 32;
        let mut best = None;
        let mut start = 0;
        let last = text.len().saturating_sub(1);
        while start < last {
            let end = (start + BLOCK).min(last);
            let window = &text[start..=end];
            let found = window[..end - start].iter().zip(&window[1..]).fold(false, |found, (one, two)| {
                found | ((one | 0x20 == pair[0]) & ((two | 0x20 == pair[1]) | (*two < b'0')))
            });
            let Some(at) = found.then(|| (start..end).find(|&at| is_pair(at) && starts_word(text, at))).flatten() else {
                start = end;
                continue;
            };
            let line_start = text[..at].iter().rposition(|byte| *byte == b'\n').map_or(0, |end| end + 1);
            let line_end = text[at..].iter().position(|byte| *byte == b'\n').map_or(text.len(), |length| at + length);
            best = best.max(self.keyword_score(&lines[line_start..line_end]));
            if best.is_some_and(|best| best >= enough) {
                break;
            }
            start = line_end + 1;
        }
        best
    }

    /// The score of a title that has the query with a typing error: one wrong,
    /// missing, extra, or swapped letter in a word of 4 to 7 letters, two in a
    /// longer one. Slower than `score`: ask only when nothing matches.
    pub fn typo_score(&self, title: &str) -> Option<i32> {
        if self.words.is_empty() || self.squashed.len() < 4 {
            return None;
        }
        // An error is wrong for at most one letter of the query.
        let missing = (self.letters & !letter_mask(title.bytes())).count_ones() as usize;
        if title.is_ascii() && missing > self.words.iter().map(|word| allowed_typos(word)).sum::<usize>().max(2) {
            return None;
        }
        with_scored_text(title, |text| self.score_typos(text))
    }

    fn score_typos(&self, text: &[u8]) -> Option<i32> {
        let starts = WordStarts::of(text);
        // "gogle chrome" word by word, "fire fox" as one word.
        let by_word = self.words.iter().try_fold(0, |edits, word| {
            Some(edits + starts.iter().filter_map(|start| typo_edits(word, &text[start..])).min()?)
        });
        let edits = by_word.or_else(|| {
            starts.iter().filter_map(|start| typo_edits(&self.squashed, &text[start..])).min()
        })?;
        if edits == 0 {
            return None;
        }
        let edits = edits.min(3);
        let letters = text.iter().filter(|byte| is_letter(**byte)).count();
        if letters.abs_diff(self.squashed.len()) <= edits {
            return Some(WHOLE_TYPO - 20 * (edits as i32 - 1));
        }
        let first = typo_edits(&self.words[0], text).is_some();
        Some(TYPO - 30 * edits as i32 + 5 * i32::from(first))
    }

    /// The bytes of a query with symbols ("c++"), where every byte counts.
    pub(super) fn symbols(&self) -> Option<&[u8]> {
        let plain = self.lower.bytes().all(|byte| is_letter(byte) || is_separator(byte));
        (!plain).then_some(self.lower.as_bytes())
    }

    /// A word of the query starts with `text`.
    pub fn has_word_start(&self, text: &str) -> bool {
        self.words.iter().any(|word| word.starts_with(text.as_bytes()))
    }

    fn score_title(&self, title: &[u8]) -> Option<i32> {
        if self.lower.is_empty() || title.is_empty() {
            return None;
        }
        // Every rule needs all letters of the query, and most titles lack one.
        if self.letters & !letter_mask(title.iter().copied()) != 0 {
            return None;
        }
        let query = self.lower.as_bytes();
        if literal_at(title, 0, query) {
            return Some(match title.get(query.len()) {
                None => EXACT,
                Some(_) if ends_word(title, query.len()) => PREFIX_WORD,
                Some(_) => PREFIX,
            });
        }
        if self.squashed.is_empty() {
            // The query has symbols: only the text as it is counts.
            let at = (1..title.len()).find(|&at| literal_at(title, at, query))?;
            return Some(if starts_word(title, at) { WORD_START } else { INSIDE_WORD });
        }
        let starts = WordStarts::of(title);
        let mut best = 0;
        for start in starts.iter() {
            let Some(found) = self.found_at(title, start) else { continue };
            let score = match (start == starts.first(), &found) {
                (true, _) if all_letters(title, &self.squashed) => EXACT_SQUASHED,
                (true, found) => PREFIX_SQUASHED + 10 * i32::from(found.whole_word),
                (false, Found { literal: true, whole_word }) => if *whole_word { WORD } else { WORD_START },
                (false, Found { literal: false, whole_word }) => WORD_SQUASHED + 15 * i32::from(*whole_word),
            };
            best = best.max(score);
        }
        if best < INITIALS && self.words.len() == 1 && self.squashed.len() >= 2 {
            best = best.max(starts.initials(title, &self.squashed).unwrap_or(0));
        }
        if best > 0 {
            return Some(best);
        }
        if self.words.len() > 1 {
            return self.score_words(title, &starts);
        }
        // Two letters are inside most titles, and in order in almost all.
        if self.squashed.len() < 3 {
            return None;
        }
        if let Some(chain) = starts.chain(title, &self.squashed, 0).filter(|chain| chain.skipped <= 1) {
            return Some(if chain.skipped == 0 && chain.whole_end { WORD_CHAIN } else { WORD_CHAIN_LOOSE });
        }
        if (1..title.len()).any(|at| literal_at(title, at, &self.squashed)) {
            return Some(INSIDE_WORD);
        }
        scattered(title, &starts, &self.squashed)
    }

    /// Every word of the query, in any order.
    fn score_words(&self, title: &[u8], starts: &WordStarts) -> Option<i32> {
        let mut at_starts = true;
        let mut whole = 0usize;
        for word in &self.words {
            let mut hits = starts.iter().filter(|&start| literal_at(title, start, word)).peekable();
            if hits.peek().is_some() {
                whole += usize::from(hits.any(|start| ends_word(title, start + word.len())));
            } else if word.len() >= 2 && starts.initials(title, word).is_some() {
                // "vs code": initials, then a word.
            } else if word.len() >= 3 && (1..title.len()).any(|at| literal_at(title, at, word)) {
                at_starts = false;
            } else {
                return None;
            }
        }
        let count = self.words.len();
        // "security windows" is Windows Security, not a longer title with both.
        let every_word = at_starts && whole == count && starts.count == count;
        let base = if at_starts { ALL_WORD_STARTS } else { ALL_WORDS };
        Some(base + (5 * whole / count) as i32 + 10 * i32::from(every_word))
    }

    fn score_keyword(&self, keyword: &[u8]) -> Option<i32> {
        let query = self.lower.as_bytes();
        if literal_at(keyword, 0, query) {
            return Some(match keyword.len() == query.len() {
                true => KEYWORD_CAP,
                false => KEYWORD_START + 5 * i32::from(ends_word(keyword, query.len())),
            });
        }
        if self.squashed.is_empty() {
            return None;
        }
        // The first letters differ in almost every keyword: find word starts
        // only where the first letter of the query is.
        let first = self.squashed[0];
        for at in 0..keyword.len() {
            if keyword[at].to_ascii_lowercase() != first || !starts_word(keyword, at) {
                continue;
            }
            if let Some(found) = self.found_at(keyword, at) {
                return match at {
                    0 if all_letters(keyword, &self.squashed) => Some(KEYWORD_CAP),
                    0 => Some(KEYWORD_START),
                    _ if self.squashed.len() < 3 => None,
                    _ => Some(KEYWORD_WORD + 10 * i32::from(found.whole_word)),
                };
            }
        }
        if self.words.len() < 2 {
            return None;
        }
        let has_word = |word: &Vec<u8>| {
            (0..keyword.len()).any(|at| literal_at(keyword, at, word) && starts_word(keyword, at))
        };
        self.words.iter().all(has_word).then_some(KEYWORD_WORD)
    }

    /// The query at `start`, apart from separators.
    fn found_at(&self, text: &[u8], start: usize) -> Option<Found> {
        let mut at = start;
        for &wanted in &self.squashed {
            while !is_letter(*text.get(at)?) {
                at += 1;
            }
            if text[at].to_ascii_lowercase() != wanted {
                return None;
            }
            at += 1;
        }
        Some(Found {
            literal: at - start == self.lower.len() && literal_at(text, start, self.lower.as_bytes()),
            whole_word: ends_word(text, at),
        })
    }
}

/// The byte positions where the words of a title start, inside "CrystalDiskMark"
/// too.
struct WordStarts {
    at: [u16; MAX_WORDS],
    count: usize,
}

impl WordStarts {
    fn of(text: &[u8]) -> Self {
        let mut words = Self { at: [0; MAX_WORDS], count: 0 };
        for at in 0..text.len().min(usize::from(u16::MAX)) {
            if words.count < MAX_WORDS && starts_word(text, at) {
                words.at[words.count] = at as u16;
                words.count += 1;
            }
        }
        words
    }

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.at[..self.count].iter().map(|&at| usize::from(at))
    }

    fn first(&self) -> usize {
        usize::from(self.at[0])
    }

    /// The query is the first letters of words that follow each other, from
    /// the first word on.
    fn initials(&self, text: &[u8], query: &[u8]) -> Option<i32> {
        if query.len() > self.count {
            return None;
        }
        self.iter()
            .zip(query)
            .all(|(start, letter)| text[start].to_ascii_lowercase() == *letter)
            .then_some(if query.len() == self.count { INITIALS } else { INITIALS_START })
    }

    /// The query is the starts of words in order ("vscode": v, s, code), from
    /// the word `word` on.
    fn chain(&self, text: &[u8], query: &[u8], word: usize) -> Option<Chain> {
        let start = usize::from(*self.at[..self.count].get(word)?);
        let end = self.at[..self.count].get(word + 1).map_or(text.len(), |&next| usize::from(next));
        let shared = text[start..end]
            .iter()
            .zip(query)
            .take_while(|(letter, wanted)| letter.to_ascii_lowercase() == **wanted)
            .count();
        if shared == query.len() {
            return Some(Chain { skipped: 0, whole_end: ends_word(text, start + shared) });
        }
        // The longest start first: a shorter one leaves letters for the next words.
        (1..=shared).rev().find_map(|taken| {
            (word + 1..self.count).find_map(|next| {
                let rest = self.chain(text, &query[taken..], next)?;
                Some(Chain { skipped: rest.skipped + next - word - 1, ..rest })
            })
        })
    }
}

struct Chain {
    /// The words left out between the first and the last one.
    skipped: usize,
    /// The query ends where a word ends.
    whole_end: bool,
}

/// The letters of the query in order, close together in one word: "pwsh" in
/// "PowerShell". Across words or with wider gaps they are in almost any title.
fn scattered(text: &[u8], starts: &WordStarts, query: &[u8]) -> Option<i32> {
    if query.len() < 4 {
        return None;
    }
    let allowed = query.len() / 2 + 1;
    let gaps = starts
        .iter()
        .filter(|&start| text[start].to_ascii_lowercase() == query[0])
        .filter_map(|start| {
            let mut found = 0;
            let mut gaps = 0;
            for byte in &text[start..] {
                if byte.to_ascii_lowercase() == query[found] {
                    found += 1;
                    if found == query.len() {
                        return Some(gaps);
                    }
                } else {
                    gaps += 1;
                    if gaps > allowed || !is_letter(*byte) {
                        return None;
                    }
                }
            }
            None
        })
        .min()?;
    Some(SCATTERED - 10 * gaps as i32)
}

pub(super) fn allowed_typos(word: &[u8]) -> usize {
    match word.len() {
        4..=7 => 1,
        8..=MAX_TYPO_BYTES => 2,
        _ => 0,
    }
}

/// The typing errors (at most 2) that make `word` (lowercase) the start of
/// `text`, or `None`. The first letter must be right, or swapped with the second.
fn typo_edits(word: &[u8], text: &[u8]) -> Option<usize> {
    let letter = |at: usize| text.get(at).map(u8::to_ascii_lowercase);
    let first = word.first().copied();
    if letter(0) != first && (letter(1) != first || letter(0) != word.get(1).copied()) {
        return None;
    }
    if literal_at(text, 0, word) {
        return Some(0);
    }
    let allowed = allowed_typos(word);
    if allowed == 0 {
        return None;
    }
    let mut lower = [0; MAX_TYPO_BYTES + 2];
    let length = text.len().min(word.len() + allowed);
    lower[..length].copy_from_slice(&text[..length]);
    lower.make_ascii_lowercase();
    let text = &lower[..length];
    // Edit distance with swaps, three rows at a time.
    let mut rows = [[0usize; MAX_TYPO_BYTES + 3]; 3];
    for (column, cell) in rows[0].iter_mut().enumerate() {
        *cell = column;
    }
    for row in 1..=word.len() {
        let (now, last, before) = (row % 3, (row + 2) % 3, (row + 1) % 3);
        rows[now][0] = row;
        for column in 1..=text.len() {
            let same = word[row - 1] == text[column - 1];
            let mut edits = (rows[last][column - 1] + usize::from(!same))
                .min(rows[last][column] + 1)
                .min(rows[now][column - 1] + 1);
            if row > 1 && column > 1 && word[row - 1] == text[column - 2] && word[row - 2] == text[column - 1] {
                edits = edits.min(rows[before][column - 2] + 1);
            }
            rows[now][column] = edits;
        }
    }
    // The text can go on after the word: the user is still typing.
    let edits = *rows[word.len() % 3][..=text.len()].iter().min()?;
    (edits <= allowed).then_some(edits)
}

/// One bit for each letter that is in the text, the same for both cases. Some
/// letters share a bit with a digit or a symbol, so it only rules titles out.
fn letter_mask(text: impl Iterator<Item = u8>) -> u32 {
    text.fold(0, |mask, byte| mask | 1 << (byte & 31))
}

/// `query` (lowercase) is in `text` at `start`.
fn literal_at(text: &[u8], start: usize, query: &[u8]) -> bool {
    text.len() >= start + query.len()
        && text[start..].iter().zip(query).all(|(byte, wanted)| byte.to_ascii_lowercase() == *wanted)
}

/// The letters of `text` are `squashed` and no more.
fn all_letters(text: &[u8], squashed: &[u8]) -> bool {
    text.iter().filter(|byte| is_letter(**byte)).count() == squashed.len()
}

/// The text that the rules compare: ASCII text as it is, because its lowercase
/// is ASCII lowercase, byte for byte. In other text only the case of a word
/// start inside a word ("OneDrive") is lost.
pub(super) fn with_scored_text<T>(text: &str, score: impl FnOnce(&[u8]) -> T) -> T {
    if text.is_ascii() { score(text.as_bytes()) } else { score(text.to_lowercase().as_bytes()) }
}

/// Letters and digits. A byte outside ASCII is part of a letter.
pub(super) fn is_letter(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || !byte.is_ascii()
}

fn is_separator(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'-' | b'_' | b'.' | b'/' | b'\\' | b',' | b'&' | b'(' | b')')
}

pub(super) fn starts_word(text: &[u8], at: usize) -> bool {
    let byte = text[at];
    if !is_letter(byte) {
        return false;
    }
    let Some(before) = at.checked_sub(1).map(|at| text[at]) else {
        return true;
    };
    // "DiskMark" at M, and "VSLauncher" at L.
    let inside = byte.is_ascii_uppercase()
        && (!before.is_ascii_uppercase() || text.get(at + 1).is_some_and(u8::is_ascii_lowercase));
    !is_letter(before) || inside
}

fn ends_word(text: &[u8], end: usize) -> bool {
    text.get(end).is_none_or(|byte| !is_letter(*byte)) || starts_word(text, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(query: &str, title: &str, keywords: &[&str]) -> i32 {
        Query::new(query).score_with_keywords(title, keywords).unwrap_or(0)
    }

    /// Each title scores above the next one, and the last one matches.
    #[track_caller]
    fn in_order(query: &str, entries: &[(&str, &[&str])]) {
        let scores: Vec<i32> = entries.iter().map(|(title, keywords)| score(query, title, keywords)).collect();
        assert!(scores.windows(2).all(|pair| pair[0] > pair[1]) && scores[scores.len() - 1] > 0, "{query}: {scores:?}");
    }

    #[test]
    fn a_title_that_starts_with_the_query_beats_a_whole_keyword_match() {
        in_order("disk", &[("Disk Cleanup", &[]), ("Resource Monitor", &["disk"])]);
    }

    #[test]
    fn a_whole_keyword_match_beats_a_title_that_contains_the_query() {
        in_order("code", &[("Visual Studio Code", &["code"]), ("Barcode Reader", &[])]);
    }

    #[test]
    fn the_name_people_use_beats_a_title_that_only_starts_with_it() {
        in_order("code", &[("Visual Studio Code", &["code"]), ("Codex", &[]), ("Snippets", &["code"])]);
    }

    #[test]
    fn a_word_start_beats_the_inside_of_a_word() {
        in_order("lock", &[("Lock", &[]), ("Lock screen", &[]), ("Dynamic lock", &[]), ("BitLocker", &[])]);
        in_order("mark", &[("CrystalDiskMark 9", &[]), ("Benchmark", &[])]);
    }

    #[test]
    fn initials_find_a_title() {
        in_order("tm", &[("Task Manager", &[]), ("Task Manager Help", &[])]);
        in_order("vsc", &[("Visual Studio Code", &[]), ("Visual Studio Code Insiders", &[])]);
        // Two letters inside or across words are no match.
        assert_eq!(score("tm", "Print Management", &[]), 0);
        assert_eq!(score("tm", "Spotify Premium", &[]), 0);
    }

    #[test]
    fn separators_do_not_count() {
        for (query, title) in [
            ("wifi", "Wi-Fi"),
            ("wi fi", "Wi-Fi"),
            ("nodejs", "Node.js"),
            ("nightlight", "Night Light"),
            ("rust desk", "RustDesk"),
        ] {
            assert_eq!(MatchClass::of(score(query, title, &[])), MatchClass::Whole, "{query}");
        }
        for query in ["7zip", "7-zip", "7 zip"] {
            assert_eq!(MatchClass::of(score(query, "7-Zip File Manager", &[])), MatchClass::Start, "{query}");
        }
        // Other symbols do count.
        assert_eq!(score("c++", "Calculator", &[]), 0);
        assert!(score("c++", "Learn C++", &[]) > 0);
    }

    #[test]
    fn words_match_in_any_order() {
        in_order("code visual", &[("Visual Studio Code", &[]), ("Barcode Visualizer", &[])]);
        in_order(
            "security windows",
            &[("Windows Security", &[]), ("Windows Defender Firewall with Advanced Security", &[])],
        );
        assert!(score("vs code", "Visual Studio Code", &[]) >= ALL_WORD_STARTS);
        assert_eq!(score("code visual", "Visual Studio", &[]), 0);
    }

    #[test]
    fn word_starts_and_close_letters_find_a_title() {
        in_order("vscode", &[("Visual Studio Code", &[]), ("Visual Studio Source Code", &[])]);
        in_order("taskman", &[("Taskman", &[]), ("Task Manager", &[]), ("Task List Manager", &[])]);
        // A chain that ends inside a word is less than a typing error in a whole title.
        assert!(Query::new("pant").typo_score("Paint") > Query::new("pant").score("Pen and Touch"));
        in_order("pwsh", &[("Pwsh", &[]), ("PowerShell", &[])]);
        assert_eq!(score("wifi", "Restore your files with File History", &[]), 0);
        assert_eq!(score("restart", "Revo Uninstaller on the Web", &[]), 0);
    }

    #[test]
    fn a_keyword_matches_only_where_a_word_starts() {
        assert_eq!(score("ethernet", "Google Chrome", &["access the internet"]), 0);
        assert_eq!(score("env", "Visual Studio", &["devenv"]), 0);
        assert_eq!(score("cmd", "Command Prompt", &["cmd"]), KEYWORD_CAP);
        in_order("internet", &[("Internet Options", &[]), ("Google Chrome", &["access the internet"])]);
    }

    #[test]
    fn a_keyword_list_scores_as_its_best_keyword() {
        let lines = "blue light\nnight mode\nsleep\nwi-fi settings\n7 zip\nturn wireless off\nscreen brightness\ne-mail";
        for query in ["night", "wifi", "wi fi", "wireless", "7zip", "7", "mode night", "email", "zzz", "off", "brightnes", "c++"] {
            let query = Query::new(query);
            let each = lines.lines().filter_map(|line| query.keyword_score(line)).max();
            assert_eq!(query.best_keyword(lines, EXACT), each, "{}", query.lower);
            assert_eq!(query.best_keyword(lines, 0).is_some(), each.is_some(), "{}", query.lower);
        }
        assert_eq!(Query::new("mail").best_keyword("", EXACT), None);
    }

    #[test]
    fn a_typing_error_finds_a_title() {
        let typo = |query: &str, title: &str| Query::new(query).typo_score(title);
        for (query, title) in [
            ("chorme", "Google Chrome"),
            ("notpad", "Notepad"),
            ("staem", "Steam"),
            ("task manger", "Task Manager"),
            ("bluetoth", "Bluetooth"),
            ("claculatro", "Calculator"),
        ] {
            assert!(typo(query, title).is_some(), "{query}");
        }
        assert_eq!(typo("chorme", "Character Map"), None);
        // Short words have too many neighbours.
        assert_eq!(typo("cat", "Cap"), None);
        // The whole title ranks above a part of one.
        assert!(typo("visaul studio", "Visual Studio") > typo("visaul studio", "Visual Studio Code"));
        // One error ranks above two.
        assert!(typo("calculatro", "Calculator") > typo("claculatro", "Calculator"));
    }

    #[test]
    fn text_outside_ascii_matches_without_case() {
        assert_eq!(score("הגד", "הגדרות", &[]), PREFIX);
        assert_eq!(score("éditeur", "ÉDITEUR", &[]), EXACT);
        assert!(score("photo", "Éditeur Photo", &[]) >= WORD_START);
    }
}
