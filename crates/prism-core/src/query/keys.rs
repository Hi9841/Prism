//! Keys that rule an entry out for a query without a read of its text.
//!
//! `score` is the truth. A key only says that no rule of its table can hold:
//! most of the 11,000 titles and keywords lack a letter of the query, or have
//! no word that starts with its first letters, so a keystroke reads only the
//! few that are left. A wrong "maybe" costs time. A wrong "no" loses a row, so
//! each test here says which rules it stands on, and
//! `keys_never_lose_a_match` compares both ways of searching.

use super::score::{allowed_typos, is_letter, starts_word, with_scored_text, Query};

/// One bit for each letter, each digit, and each group of the other bytes.
fn bit(byte: u8) -> u32 {
    match byte.to_ascii_lowercase() {
        byte @ b'a'..=b'z' => u32::from(byte - b'a'),
        byte @ b'0'..=b'9' => 26 + u32::from(byte - b'0'),
        byte => 36 + u32::from(byte % 28),
    }
}

fn letters_of(text: &[u8]) -> u64 {
    text.iter().fold(0, |mask, byte| mask | 1 << bit(*byte))
}

/// A bit number below `1 << bits` for letters that follow each other.
fn hash(letters: &[u8], bits: u32) -> u32 {
    let joined = letters.iter().fold(1, |joined: u32, byte| joined << 6 | bit(*byte));
    joined.wrapping_mul(0x9e37_79b1) >> (32 - bits)
}

/// The pairs of letters of a text without its separators ("Wi-Fi" has "if").
fn pairs_of(text: &[u8]) -> u64 {
    let mut last = None;
    let mut pairs = 0;
    for &byte in text.iter().filter(|byte| is_letter(**byte)) {
        if let Some(last) = last.replace(byte) {
            pairs |= 1 << hash(&[last, byte], 6);
        }
    }
    pairs
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TitleKey {
    letters: u64,
    /// The letters that start a word.
    starts: u64,
    pairs: u64,
}

impl TitleKey {
    pub(crate) fn of(title: &str) -> Self {
        with_scored_text(title, |text| Self {
            letters: letters_of(text),
            starts: (0..text.len()).filter(|&at| starts_word(text, at)).fold(0, |mask, at| mask | 1 << bit(text[at])),
            pairs: pairs_of(text),
        })
    }
}

/// The first two and the first three letters of each word of the keywords of
/// an entry, separators left out.
#[derive(Clone, Copy, Debug)]
pub(crate) struct KeywordKey([u64; 4]);

impl KeywordKey {
    pub(crate) fn of<'a>(keywords: impl IntoIterator<Item = &'a str>) -> Self {
        let mut key = Self([0; 4]);
        for keyword in keywords {
            with_scored_text(keyword, |text| {
                for at in (0..text.len()).filter(|&at| starts_word(text, at)) {
                    let mut letters = text[at..].iter().copied().filter(|byte| is_letter(*byte));
                    let start = [letters.next(), letters.next(), letters.next()].map(|byte| byte.unwrap_or(0));
                    if start[1] != 0 {
                        key.insert(&start[..2]);
                    }
                    if start[2] != 0 {
                        key.insert(&start);
                    }
                }
            });
        }
        key
    }

    /// The word of the key and its bit for the letters that start a word.
    fn place(letters: &[u8]) -> (usize, u64) {
        let place = hash(letters, 8);
        (place as usize / 64, 1 << (place % 64))
    }

    fn insert(&mut self, letters: &[u8]) {
        let (word, bit) = Self::place(letters);
        self.0[word] |= bit;
    }

    fn has(&self, (word, bit): (usize, u64)) -> bool {
        self.0[word] & bit == bit
    }
}

/// A word of the query, or the whole query without separators.
struct Part {
    /// The bits of the first letter and of the second one.
    first: u64,
    second: u64,
    pairs: u64,
    /// A title can have it inside a word: that rule needs three letters.
    inside: bool,
    /// The places of its first two and first three letters in a `KeywordKey`;
    /// no bit when it has fewer.
    starts: [(usize, u64); 2],
}

impl Part {
    fn of(letters: &[u8]) -> Self {
        let letter = |at: usize| letters.get(at).map_or(0, |byte| 1 << bit(*byte));
        let start = |count: usize| letters.get(..count).map_or((0, 0), KeywordKey::place);
        Self {
            first: letter(0),
            second: letter(1),
            pairs: pairs_of(letters),
            inside: letters.len() >= 3,
            starts: [start(2), start(3)],
        }
    }

    fn starts_a_word(&self, title: &TitleKey) -> bool {
        self.first & title.starts != 0
    }

    fn pairs_in(&self, title: &TitleKey) -> bool {
        self.pairs & !title.pairs == 0
    }

    fn starts_a_keyword(&self, key: &KeywordKey) -> bool {
        key.has(self.starts[0]) & key.has(self.starts[1])
    }

    /// A typing error leaves the first letter, or swaps it with the second.
    fn starts_with_typo(&self, title: &TitleKey) -> bool {
        (self.first | self.second) & title.starts != 0
    }
}

/// What an entry needs to match a query.
pub(crate) struct QueryKey {
    letters: u64,
    /// `None`: the query has symbols, and only its text as it is counts.
    whole: Option<Part>,
    /// The words of a query with more than one.
    words: Vec<Part>,
    /// One letter is no keyword match.
    in_keywords: bool,
    /// The letters that a title can lack and still match with typing errors;
    /// `None`: the query is too short for the typo pass.
    typos: Option<u32>,
}

impl QueryKey {
    pub(crate) fn of(query: &Query) -> Self {
        let whole = (!query.squashed.is_empty()).then(|| Part::of(&query.squashed));
        let words = if query.words.len() > 1 { query.words.iter().map(|word| Part::of(word)).collect() } else { Vec::new() };
        let by_word = query.words.iter().map(|word| allowed_typos(word)).sum::<usize>();
        let allowed = by_word.max(allowed_typos(&query.squashed));
        Self {
            letters: if whole.is_some() { letters_of(&query.squashed) } else { query.symbols().map_or(0, letters_of) },
            whole,
            words,
            in_keywords: query.lower.len() >= 2,
            typos: (!query.words.is_empty() && query.squashed.len() >= 4).then_some(allowed as u32),
        }
    }

    /// Calls `found` with each entry that can match, and says where: in its
    /// title, in its keywords.
    pub(crate) fn scan(
        &self,
        titles: &[TitleKey],
        keywords: &[KeywordKey],
        mut found: impl FnMut(usize, bool, bool),
    ) {
        let entries = titles.iter().zip(keywords).enumerate();
        match &self.whole {
            // One word, the usual query: the same tests as below without a
            // branch, because they run for every entry on every keystroke.
            Some(word) if self.words.is_empty() => {
                for (entry, (title, keywords)) in entries {
                    let in_title = (self.letters & !title.letters == 0)
                        & (word.starts_a_word(title) | (word.inside & word.pairs_in(title)));
                    let in_keywords = self.in_keywords & word.starts_a_keyword(keywords);
                    if in_title | in_keywords {
                        found(entry, in_title, in_keywords);
                    }
                }
            }
            _ => {
                for (entry, (title, keywords)) in entries {
                    let (in_title, in_keywords) = (self.allows_title(title), self.allows_keywords(keywords));
                    if in_title || in_keywords {
                        found(entry, in_title, in_keywords);
                    }
                }
            }
        }
    }

    /// False when `Query::score` gives `None` for the title.
    ///
    /// Every rule needs every letter of the query. A match at a word start, the
    /// initials, a chain of word starts, and close letters need the first
    /// letter at a word start. The query inside a word needs all its pairs. A
    /// query of more words matches as one text at a word start, or word by word.
    pub(crate) fn allows_title(&self, title: &TitleKey) -> bool {
        if self.letters & !title.letters != 0 {
            return false;
        }
        let Some(whole) = &self.whole else { return true };
        if self.words.is_empty() {
            return whole.starts_a_word(title) || whole.inside && whole.pairs_in(title);
        }
        whole.starts_a_word(title) && whole.pairs_in(title)
            || self.words.iter().all(|word| word.starts_a_word(title) || word.inside && word.pairs_in(title))
    }

    /// False when `Query::keyword_score` gives `None` for every keyword.
    ///
    /// A keyword matches where a word starts with the query, separators left
    /// out, or has a word start for each word of the query.
    pub(crate) fn allows_keywords(&self, key: &KeywordKey) -> bool {
        self.in_keywords
            && self.whole.as_ref().is_none_or(|whole| {
                whole.starts_a_keyword(key)
                    || !self.words.is_empty() && self.words.iter().all(|word| word.starts_a_keyword(key))
            })
    }

    /// False when `Query::typo_score` gives `None` for the title. One typing
    /// error is wrong for at most one letter of the query.
    pub(crate) fn allows_typos(&self, title: &TitleKey) -> bool {
        let (Some(allowed), Some(whole)) = (self.typos, &self.whole) else { return false };
        (self.letters & !title.letters).count_ones() <= allowed
            && (whole.starts_with_typo(title)
                || !self.words.is_empty() && self.words.iter().all(|word| word.starts_with_typo(title)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXTS: &[&str] = &[
        "Visual Studio Code", "CrystalDiskMark 9", "7-Zip File Manager", "Node.js", "Wi-Fi", "OneDrive", "Notepad++",
        "Learn C++ (x64)", "Microsoft Paint 3D", "a", "A B C D", "PowerShell 7 (x86)", "BitLocker", "Night Light",
        "Change User Account Control settings", "\u{c9}diteur Photo", "Stra\u{df}e", "\u{5d4}\u{5d2}\u{5d3}\u{5e8}\u{5d5}\u{5ea}",
        "\u{130}stanbul", "...", "e-mail & accounts", "Tasks.Scheduler_v2", "VSLauncher",
        "Windows Defender Firewall with Advanced Security", "50% off", "it's",
    ];

    /// What people type for a text: parts, initials, other orders, and errors.
    fn typed(text: &str) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        let words: Vec<&str> = text.split_whitespace().collect();
        let heads: Vec<String> = words.iter().map(|word| word.chars().take(2).collect()).collect();
        let mut queries = vec![
            text.to_string(),
            text.replace([' ', '-', '.'], ""),
            words.iter().filter_map(|word| word.chars().next()).collect(),
            words.iter().rev().copied().collect::<Vec<_>>().join(" "),
            heads.join(" "),
            heads.concat(),
        ];
        for start in 0..chars.len() {
            for end in start + 1..=chars.len().min(start + 9) {
                queries.push(chars[start..end].iter().collect());
            }
        }
        for at in 1..chars.len().min(12) {
            let mut swapped = chars.clone();
            swapped.swap(at, at - 1);
            let mut missing = chars.clone();
            missing.remove(at);
            let mut wrong = chars.clone();
            wrong[at] = 'q';
            queries.extend([swapped, missing, wrong].map(|chars| chars.iter().collect::<String>()));
        }
        queries
    }

    #[test]
    fn keys_never_lose_a_match() {
        let queries: Vec<String> = TEXTS.iter().flat_map(|text| typed(text)).collect();
        let titles: Vec<TitleKey> = TEXTS.iter().map(|text| TitleKey::of(text)).collect();
        let lists: Vec<KeywordKey> = TEXTS.iter().map(|text| KeywordKey::of([*text])).collect();
        let (mut hits, mut ruled_out) = (0, 0);
        for text in &queries {
            let query = Query::new(text);
            let key = QueryKey::of(&query);
            for ((title, title_key), list_key) in TEXTS.iter().zip(&titles).zip(&lists) {
                for (name, score, allowed) in [
                    ("title", query.score(title), key.allows_title(title_key)),
                    ("keyword", query.keyword_score(title), key.allows_keywords(list_key)),
                    ("typing error", query.typo_score(title), key.allows_typos(title_key)),
                ] {
                    assert!(allowed || score.is_none(), "{name} {title:?} for {text:?}: {score:?}");
                    hits += usize::from(score.is_some());
                    ruled_out += usize::from(!allowed);
                }
            }
            let mut scanned = Vec::new();
            key.scan(&titles, &lists, |entry, title, keywords| scanned.push((entry, title, keywords)));
            let each = titles.iter().zip(&lists).enumerate();
            let each = each.map(|(entry, (title, list))| (entry, key.allows_title(title), key.allows_keywords(list)));
            assert_eq!(scanned, each.filter(|(_, title, list)| *title || *list).collect::<Vec<_>>(), "{text:?}");
        }
        // The test means something: there are matches, and the keys rule out most of the rest.
        assert!(hits > 4_000 && ruled_out > 80_000, "{hits} matches, {ruled_out} ruled out");
    }
}
