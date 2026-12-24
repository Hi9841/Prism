use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use super::store::{FileStore, IndexCandidates, NameQuery};
use super::types::{
    CandidateEntry, FileEntry, FileSearchError, FileSearchErrorKind, FileSearchResponse,
    VolumeCoverage,
};

const DEFAULT_LIMIT: usize = 10;
/// The most results one search returns. The palette asks for one page at a
/// time and raises its limit as the user scrolls, up to this cap.
pub const MAX_LIMIT: usize = 500;

pub fn clamp_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

pub fn path_depth(path: &str) -> usize {
    path.bytes().filter(|&b| b == b'\\' || b == b'/').count()
}

/// Answers a typed text: the entries of a folder for a path, else the best rows
/// of the index. An index row can be of a file that is gone (see [`gone_paths`]).
#[allow(clippy::too_many_arguments)]
pub fn search_with_generation(
    query: &str,
    limit: Option<usize>,
    store: &FileStore,
    search_generation: &AtomicU64,
    generation: u64,
    volumes: &[VolumeCoverage],
    total_indexed: u64,
    indexing: bool,
    ready: bool,
) -> FileSearchResponse {
    let query = query.trim();
    let limit = clamp_limit(limit);
    let answer = |items, path_browse, error| FileSearchResponse {
        items,
        ready,
        indexing,
        path_browse,
        volumes: volumes.to_vec(),
        total_indexed,
        error,
    };
    let is_cancelled = || search_generation.load(AtomicOrdering::Acquire) != generation;
    if is_cancelled() {
        return answer(Vec::new(), false, None);
    }
    if let Some(result) = browse_path_with_errors(query, limit) {
        return match result {
            Ok(items) => answer(items, true, None),
            Err(message) => {
                let kind = FileSearchErrorKind::DirectoryAccess;
                answer(Vec::new(), true, Some(FileSearchError { kind, message }))
            }
        };
    }
    if query.chars().count() < 2 {
        return answer(Vec::new(), false, None);
    }
    let rows = ranked_rows(store, query, limit, &is_cancelled);
    answer(rows.into_iter().map(file_entry).collect(), false, None)
}

/// The paths that have no file or folder.
///
/// The index follows the journal of a volume within about a second, and a
/// volume without a journal only from walk to walk, so a row can outlive its
/// file. A check costs about 25 us, more than a tenth of a whole search, so the
/// caller checks the rows that it shows and not the others.
pub fn gone_paths(paths: Vec<String>) -> Vec<String> {
    paths.into_iter().filter(|path| !Path::new(path).exists()).collect()
}

/// The best rows for a typed text.
pub fn ranked_rows(
    store: &FileStore,
    query: &str,
    limit: usize,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Vec<CandidateEntry> {
    let text = file_words(query);
    let words: Vec<&str> = text.split_whitespace().collect();
    let query = NameQuery::new(&text, &words);
    let mut rows = distinct_rows(store, &query, limit, is_cancelled);
    if rows.len() == limit && lacks_a_program(store, &query, &rows) {
        rows = distinct_rows(store, &query, limit * 4, is_cancelled);
    }
    programs_first(&mut rows);
    rows.truncate(limit);
    rows
}

/// The best `wanted` rows, each path once: a file that was deleted and made
/// again can have two entries for a moment. Fewer rows mean that there are no
/// more, which the palette takes as the end of the list.
fn distinct_rows(
    store: &FileStore,
    query: &NameQuery<'_>,
    wanted: usize,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Vec<CandidateEntry> {
    let mut asked = wanted;
    loop {
        let IndexCandidates { entries: mut rows, typos } = store.candidates(query, asked, true, is_cancelled);
        rows.extend(typos.into_iter().map(|(row, _)| row));
        let are_all = rows.len() < asked;
        rows.sort_by(result_order);
        let mut distinct: Vec<CandidateEntry> = Vec::with_capacity(wanted.min(rows.len()));
        for row in rows {
            let same = |other: &CandidateEntry| {
                other.display_path.len() == row.display_path.len()
                    && other.display_path.eq_ignore_ascii_case(&row.display_path)
            };
            if distinct.len() < wanted && !distinct.iter().any(same) {
                distinct.push(row);
            }
        }
        if distinct.len() == wanted || are_all {
            return distinct;
        }
        asked += wanted;
    }
}

const PROGRAM_EXTENSIONS: &[&str] = &["exe", "lnk", "msi", "bat", "cmd", "ps1"];
/// What a build leaves beside a program.
const BY_PRODUCT_EXTENSIONS: &[&str] = &["d", "pdb", "rlib", "obj", "lib", "exp", "ilk"];

/// For a program or a by-product: the name without the extension, and whether it
/// is a program.
fn built(row: &CandidateEntry) -> Option<(&str, bool)> {
    let (name, extension) = row.lower_name.rsplit_once('.')?;
    let is_program = PROGRAM_EXTENSIONS.contains(&extension);
    (is_program || BY_PRODUCT_EXTENSIONS.contains(&extension)).then_some((name, is_program))
}

/// The names that a build left fill the page to its end, and the query finds a
/// program of one of these names, which is not on the page.
fn lacks_a_program(store: &FileStore, query: &NameQuery<'_>, rows: &[CandidateEntry]) -> bool {
    let end = rows.last().map_or(0, |row| row.score);
    let mut looked_up = "";
    rows.iter().rev().take_while(|row| row.score <= end + PROGRAM_SCORE_GAP).any(|row| {
        let Some((name, false)) = built(row).filter(|(name, _)| *name != looked_up) else { return false };
        looked_up = name;
        !rows.iter().any(|row| built(row) == Some((name, true)))
            && PROGRAM_EXTENSIONS
                .iter()
                .map(|extension| format!("{name}.{extension}"))
                .any(|program| query.admits(&program) && store.has_name(&program))
    })
}

/// An extension is worth a few points of a score. A larger difference comes from
/// the folder.
const PROGRAM_SCORE_GAP: i32 = 3;

/// Puts "tool.exe" before the shorter name "tool.d". Only programs and
/// by-products with one name but for the extension change places, and only with
/// each other: every other row stays where it is.
fn programs_first(rows: &mut [CandidateEntry]) {
    for at in 0..rows.len() {
        let Some((name, false)) = built(&rows[at]) else { continue };
        let places: Vec<usize> = (at..rows.len())
            .filter(|&place| {
                (rows[place].score - rows[at].score).abs() <= PROGRAM_SCORE_GAP
                    && built(&rows[place]).is_some_and(|(other, _)| other == name)
            })
            .collect();
        let mut group: Vec<CandidateEntry> = places.iter().map(|&place| rows[place].clone()).collect();
        group.sort_by_key(|row| built(row).is_some_and(|(_, is_program)| !is_program));
        places.into_iter().zip(group).for_each(|(place, row)| rows[place] = row);
    }
}

/// The words to find in file names. No name has a "*": "*.png" asks for ".png",
/// "report*.pdf" for both parts. In a calculation ("12*8") it is no wildcard,
/// or the result would stand above every file with a 12 and an 8 in its name.
fn file_words(query: &str) -> String {
    let lower = query.to_lowercase();
    if !lower.contains('*') || !lower.contains(char::is_alphabetic) {
        return lower;
    }
    lower.replace('*', " ").trim().to_owned()
}

fn file_entry(item: CandidateEntry) -> FileEntry {
    let (parent, name) = item.display_path.rsplit_once('\\').unwrap_or(("", &item.display_path));
    // The parent of `C:\\name` is the root, which keeps its separator.
    let parent = if parent.ends_with(':') { format!("{parent}\\") } else { parent.to_owned() };
    FileEntry { name: name.to_owned(), parent, path: item.display_path, is_directory: item.is_directory, thumbnail: None }
}

/// The order of the rows: score, then the shorter and alphabetically first
/// name, then the shallower and shorter path.
fn result_order(item_a: &CandidateEntry, item_b: &CandidateEntry) -> Ordering {
    item_b
        .score
        .cmp(&item_a.score)
        .then_with(|| item_a.lower_name.len().cmp(&item_b.lower_name.len()))
        .then_with(|| item_a.lower_name.cmp(&item_b.lower_name))
        .then_with(|| path_depth(&item_a.display_path).cmp(&path_depth(&item_b.display_path)))
        .then_with(|| item_a.display_path.len().cmp(&item_b.display_path.len()))
        .then_with(|| cmp_lowercase(&item_a.display_path, &item_b.display_path))
}

fn cmp_lowercase(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        return a
            .bytes()
            .map(|byte| byte.to_ascii_lowercase())
            .cmp(b.bytes().map(|byte| byte.to_ascii_lowercase()));
    }
    a.to_lowercase().cmp(&b.to_lowercase())
}

/// `target_score` from which a token matches strongly: the substring tier and
/// every tier above it score at least 2,800 (3,000 minus 2 per byte of
/// position up to 100); a scattered subsequence scores about 1,000 plus 8 per
/// query character.
pub const STRONG_TOKEN_SCORE: i32 = 2_000;

/// True for a strong match: the whole name or its stem is the query, or a
/// token is at least a substring of the name. Only a name that matches every
/// token as a scattered subsequence is weak ("annual rpt" in
/// "annual_report.docx" is strong: "annual" is a prefix).
pub fn is_strong_match(
    lower_name: &str,
    is_directory: bool,
    tokens: &[&str],
    full_query: &str,
) -> bool {
    // The exact-name, exact-stem, and near-exact tiers of `name_score`.
    name_score(lower_name, is_directory, tokens, full_query)
        .is_some_and(|score| score >= NEAR_EXACT_SCORE)
        || tokens.iter().any(|token| {
            target_score(token, lower_name).is_some_and(|score| score >= STRONG_TOKEN_SCORE)
        })
}

pub(super) const DIRECTORY_BONUS: i32 = 20;

/// The score of a name: everything except the location
/// penalty. The in-memory name index scores every row with this and adds the
/// penalty it stored at load time.
pub fn name_score(
    lower_name: &str,
    is_directory: bool,
    tokens: &[&str],
    full_query: &str,
) -> Option<i32> {
    let directory_bonus = if is_directory { DIRECTORY_BONUS } else { 0 };

    if lower_name == full_query {
        return Some(EXACT_SCORE + directory_bonus);
    }

    // Exact filename without extension. The byte probe is a necessary
    // condition for `file_stem == full_query` that skips the path parse on the
    // hot path; `file_stem` still decides.
    if lower_name.len() > full_query.len()
        && lower_name.starts_with(full_query)
        && lower_name.as_bytes()[full_query.len()] == b'.'
        && Path::new(lower_name).file_stem().and_then(|s| s.to_str()) == Some(full_query)
    {
        return Some(STEM_SCORE + directory_bonus);
    }

    // The query with one more character (e.g. "agents.md" for "agent.md"):
    // below the exact tiers, far above every prefix match.
    if is_one_insertion(lower_name, full_query)
        && full_query.chars().count() >= MIN_NEAR_EXACT_QUERY_CHARS
    {
        return Some(NEAR_EXACT_SCORE + directory_bonus);
    }

    let mut total = directory_bonus;

    for token in tokens {
        total += match target_score(token, lower_name)? {
            score if tokens.len() > 1 => score.max(extension_score(token, lower_name)),
            score => score,
        };
    }

    Some(total - length_cost(lower_name.len()))
}

/// Above the start of a name (4,000), below a whole name (5,000).
pub(super) const EXTENSION_WORD_SCORE: i32 = 4_500;

/// "report pdf": a word that is the extension counts more than one that starts
/// the name, so "annual-report.pdf" ranks above the folder "report-to-pdf".
fn extension_score(token: &str, lower_name: &str) -> i32 {
    let is_extension = lower_name.strip_suffix(token).is_some_and(|stem| stem.ends_with('.'));
    if is_extension { EXTENSION_WORD_SCORE } else { 0 }
}

/// The `name_score` tiers of a name that is the query, that is the query and an
/// extension, and that is the query with one more character.
pub(super) const EXACT_SCORE: i32 = 10_000;
pub(super) const STEM_SCORE: i32 = 9_500;
pub(super) const NEAR_EXACT_SCORE: i32 = 9_000;
/// The most bytes of that one character.
pub(super) const MAX_INSERTED_BYTES: usize = 4;
/// Shorter queries change too much with one more character ("cat" -> "cart").
const MIN_NEAR_EXACT_QUERY_CHARS: usize = 4;

/// True when `name` is `query` with one character inserted before the query's
/// extension: "agents.md" for "agent.md", but not "agent.cmd", which is another
/// file type. The byte length test rejects almost every name before any
/// character is compared.
fn is_one_insertion(name: &str, query: &str) -> bool {
    let extra = name.len().wrapping_sub(query.len());
    if !(1..=MAX_INSERTED_BYTES).contains(&extra) {
        return false;
    }
    let common = name
        .bytes()
        .zip(query.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    // Both prefixes are the same bytes, so a character boundary in `name` is
    // one in `query` too.
    let mut start = common;
    while !name.is_char_boundary(start) {
        start -= 1;
    }
    if query.rfind('.').is_some_and(|dot| start > dot) {
        return false;
    }
    name[start..]
        .chars()
        .next()
        .is_some_and(|inserted| inserted.len_utf8() == extra)
        && name[start + extra..] == query[start..]
}

/// High-noise locations and filenames. The catalog leaves out only the
/// folders on the exclusion list (`walk::Exclusions`); the other system and
/// tool folders are indexed, so their matches stay findable and rank below
/// the same match in a user-authored location. Penalties are sized to sit well under the gaps
/// between quality tiers (exact 10_000, stem 9_500, near-exact 9_000, prefix
/// 4_000, substring 3_000, subsequence 1_000): a great match in Windows still
/// beats a weak match in Documents, but a same-quality match never does.
/// Dependency trees and package caches hold many copies of files nobody edits
/// (64 `agent.md` in one profile), so their penalty is larger than the 1_000
/// from exact to near-exact: "agents.md" in a user folder ranks above an
/// exact `agent.md` copy there, and still far above any prefix match.
const LOCATION_PENALTIES: &[(&str, i32)] = &[
    ("\\node_modules\\", 1_200),
    ("\\.bun\\install\\cache\\", 1_200),
    ("\\npm-cache\\", 1_200),
    ("\\pnpm\\store\\", 1_200),
    ("\\.pnpm-store\\", 1_200),
    ("\\deno\\npm\\", 1_200),
    ("\\.cargo\\registry\\", 1_200),
    ("\\go\\pkg\\mod\\", 1_200),
    ("\\.nuget\\packages\\", 1_200),
    ("\\$recycle.bin\\", 700),
    ("\\system volume information\\", 700),
    ("\\program files\\windowsapps\\", 600),
    ("\\windows\\", 600),
    ("\\windows.old\\", 500),
    ("\\$windows.~bt\\", 500),
    ("\\$windows.~ws\\", 500),
    ("\\.git\\", 400),
    ("\\.svn\\", 400),
    ("\\.hg\\", 400),
    ("\\appdata\\local\\temp\\", 300),
    ("\\recovery\\", 250),
    ("\\perflogs\\", 250),
    ("\\postgres_data\\", 200),
    ("\\pgdata\\", 200),
];

/// Noise that no location rule catches: shell view metadata, memory manager
/// spill files, the roaming profile backing store, and the folders that every
/// project has. Those are found by their full name, not on the way to it.
const NOISE_FILE_NAMES: &[&str] = &[
    "node_modules",
    "__pycache__",
    ".git",
    ".svn",
    ".hg",
    "desktop.ini",
    "thumbs.db",
    "pagefile.sys",
    "hiberfil.sys",
    "swapfile.sys",
];

/// The `LOCATION_PENALTIES` needles that can match at a separator, by the
/// ASCII-lowercase byte after it: one bit per needle.
const NEEDLES_BY_LEAD: [u32; 128] = {
    assert!(LOCATION_PENALTIES.len() <= 32);
    let mut table = [0u32; 128];
    let mut index = 0;
    while index < LOCATION_PENALTIES.len() {
        let lead = LOCATION_PENALTIES[index].0.as_bytes()[1].to_ascii_lowercase();
        table[lead as usize] |= 1 << index;
        index += 1;
    }
    table
};

/// `LOCATION_PENALTIES` needles whose final path segment starts with a given
/// ASCII-lowercase byte: one bit per needle.
const NEEDLES_BY_TAIL_LEAD: [u32; 128] = {
    let mut table = [0u32; 128];
    let mut index = 0;
    while index < LOCATION_PENALTIES.len() {
        let bytes = LOCATION_PENALTIES[index].0.as_bytes();
        let mut pos = bytes.len() - 2;
        while pos > 0 && bytes[pos] != b'\\' {
            pos -= 1;
        }
        let lead = bytes[pos + 1].to_ascii_lowercase();
        table[lead as usize] |= 1 << index;
        index += 1;
    }
    table
};

/// Result of checking whether entering folder `lower_name` below a parent
/// carrying `parent_penalty` can increase `path_penalty`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FolderPenalty {
    /// No needle ends with `lower_name` with a higher penalty: inherit `parent_penalty`.
    Unchanged,
    /// A single-segment needle (`\<name>\`) applies and no higher multi-segment
    /// needle ends with `lower_name`.
    Exact(i32),
    /// A multi-segment needle with penalty above `parent_penalty` ends with
    /// `lower_name`; evaluate `path_penalty` on the full folder path.
    NeedFullPath,
}

/// Fast-path filter for `SegmentBuilder`: skips materializing full folder paths
/// for the >99% of directories whose name cannot match any `LOCATION_PENALTIES`
/// tail above `parent_penalty`.
#[inline]
pub(super) fn folder_penalty_hint(lower_name: &str, parent_penalty: i32) -> FolderPenalty {
    let bytes = lower_name.as_bytes();
    let Some(&lead) = bytes.first().filter(|b| b.is_ascii()) else {
        return FolderPenalty::Unchanged;
    };
    let mut candidates = NEEDLES_BY_TAIL_LEAD[lead as usize];
    if candidates == 0 {
        return FolderPenalty::Unchanged;
    }
    let mut best_single = parent_penalty;
    let mut max_multi = parent_penalty;
    while candidates != 0 {
        let (needle, value) = LOCATION_PENALTIES[candidates.trailing_zeros() as usize];
        candidates &= candidates - 1;
        if value <= parent_penalty {
            continue;
        }
        let inner = &needle[1..needle.len() - 1];
        match inner.rsplit_once('\\') {
            None => {
                if inner == lower_name && value > best_single {
                    best_single = value;
                }
            }
            Some((_, tail)) => {
                if tail == lower_name && value > max_multi {
                    max_multi = value;
                }
            }
        }
    }
    if max_multi > best_single {
        FolderPenalty::NeedFullPath
    } else if best_single > parent_penalty {
        FolderPenalty::Exact(best_single)
    } else {
        FolderPenalty::Unchanged
    }
}

/// Noise penalty that depends only on the entry's lowercase filename.
#[inline]
pub(super) fn file_name_penalty(lower_name: &str) -> i32 {
    let Some(&first) = lower_name.as_bytes().first() else {
        return 0;
    };
    if !matches!(first, b'd' | b't' | b'p' | b'h' | b's' | b'n' | b'_' | b'.') {
        return 0;
    }
    if NOISE_FILE_NAMES.contains(&lower_name) || lower_name.starts_with("ntuser.dat") {
        800
    } else {
        0
    }
}

pub fn path_penalty(display_path: &str, lower_name: &str) -> i32 {
    // Every location needle starts with a separator, so a match can only
    // begin at a backslash. Testing the needles there, instead of sliding them
    // over every byte, gives the same result for a fraction of the work - the
    // name index computes this once per catalog row at load (5.8 M rows on a
    // large catalog). Only the needles whose next byte matches are tested.
    // ASCII case-insensitive, with no lowercase copy of the path.
    let bytes = display_path.as_bytes();
    let mut penalty = 0i32;
    for start in (0..bytes.len()).filter(|&index| bytes[index] == b'\\') {
        let rest = &bytes[start..];
        let Some(&lead) = rest.get(1).filter(|lead| lead.is_ascii()) else {
            continue;
        };
        let mut candidates = NEEDLES_BY_LEAD[lead.to_ascii_lowercase() as usize];
        while candidates != 0 {
            let (needle, value) = LOCATION_PENALTIES[candidates.trailing_zeros() as usize];
            candidates &= candidates - 1;
            if value > penalty
                && rest.len() >= needle.len()
                && rest[..needle.len()].eq_ignore_ascii_case(needle.as_bytes())
            {
                penalty = value;
            }
        }
    }
    penalty.max(file_name_penalty(lower_name))
}

/// No word scores more in one name.
pub(super) const BEST_WORD_SCORE: i32 = 5_000;
pub(super) const START_SCORE: i32 = 4_000;
const INSIDE_SCORE: i32 = 3_000;
pub(super) const WORD_START_BONUS: i32 = 500;
/// No text scores more that is in a name but not at its start.
pub(super) const INSIDE_SCORE_BOUND: i32 = INSIDE_SCORE + WORD_START_BONUS - 2;
const SCATTERED_SCORE: i32 = 1_000;

/// What a name of `bytes` loses against a shorter one.
#[inline]
pub(super) fn length_cost(bytes: usize) -> i32 {
    bytes.min(80) as i32
}

pub fn target_score(query: &str, target: &str) -> Option<i32> {
    if target == query {
        return Some(BEST_WORD_SCORE);
    }
    match find_bytes(target.as_bytes(), query.as_bytes()) {
        Some(0) => Some(START_SCORE),
        Some(position) => Some(inside_score(target, position)),
        None => scattered_score(query, target).ok(),
    }
}

/// The score of a text that is in `target` at `position`, not at its start.
pub(super) fn inside_score(target: &str, position: usize) -> i32 {
    let bonus = if is_word_start(target, position) { WORD_START_BONUS } else { 0 };
    INSIDE_SCORE - (position.min(100) as i32 * 2) + bonus
}

/// A separator is before `position`, which is not the start of `target`.
pub(super) fn is_word_start(target: &str, position: usize) -> bool {
    matches!(target.as_bytes()[position - 1], b' ' | b'-' | b'_' | b'.' | b'\\' | b'/')
}

/// The first place of `needle`. It compares eight places at a time and has
/// nothing to prepare, so in a file name it is faster than `str::find`.
pub(super) fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    const LOW: u64 = u64::from_le_bytes([0x01; 8]);
    const HIGH: u64 = u64::from_le_bytes([0x80; 8]);
    let (Some(&first), Some(&last)) = (needle.first(), needle.last()) else {
        return Some(0);
    };
    let places = (haystack.len() + 1).checked_sub(needle.len())?;
    // The needle can be at a place that has its first and its last byte.
    let (starts, ends) = (&haystack[..places], &haystack[needle.len() - 1..]);
    let (first_bytes, last_bytes) = (LOW * u64::from(first), LOW * u64::from(last));
    let mut at = 0;
    for (start, end) in starts.as_chunks::<8>().0.iter().zip(ends.as_chunks::<8>().0) {
        let differ = (u64::from_le_bytes(*start) ^ first_bytes) | (u64::from_le_bytes(*end) ^ last_bytes);
        // A zero byte in `differ`; above the first one, a bit can be wrong.
        let mut equal = differ.wrapping_sub(LOW) & !differ & HIGH;
        while equal != 0 {
            let place = at + equal.trailing_zeros() as usize / 8;
            if haystack[place..].starts_with(needle) {
                return Some(place);
            }
            equal &= equal - 1;
        }
        at += 8;
    }
    (at..places).find(|&place| haystack[place] == first && haystack[place..].starts_with(needle))
}

/// No text of `query`'s length scores more in [`scattered_score`].
pub(super) fn scattered_score_bound(query: &str) -> i32 {
    SCATTERED_SCORE + query.chars().count() as i32 * 8
}

/// The score of a target that has the letters of `query` in order. The error is
/// the length of the start of `target` that rules it out: another target with
/// this start does not match either.
pub(super) fn scattered_score(query: &str, target: &str) -> Result<i32, usize> {
    if query.is_ascii() {
        // Only the first byte of a letter outside ASCII counts as a gap.
        let letters = target.bytes().enumerate().filter(|(_, byte)| byte & 0xc0 != 0x80);
        return scattered_letters(query.bytes(), query.len(), letters);
    }
    scattered_letters(query.chars(), query.chars().count(), target.char_indices())
}

fn scattered_letters<T: PartialEq>(
    mut query: impl Iterator<Item = T>,
    length: usize,
    target: impl Iterator<Item = (usize, T)>,
) -> Result<i32, usize> {
    let mut wanted = query.next().ok_or(usize::MAX)?;
    let most = if length >= 3 { (length * 2).max(6) } else { usize::MAX };
    let mut started = false;
    let mut gaps = 0;
    for (at, letter) in target {
        if letter == wanted {
            started = true;
            match query.next() {
                Some(next) => wanted = next,
                None => return Ok(SCATTERED_SCORE + length as i32 * 8 - gaps.min(120) as i32),
            }
        } else if started {
            gaps += 1;
            if gaps > most {
                return Err(at + 1);
            }
        }
    }
    Err(usize::MAX)
}

pub fn browse_path_with_errors(
    query: &str,
    limit: usize,
) -> Option<Result<Vec<FileEntry>, String>> {
    let limit = limit.clamp(1, MAX_LIMIT);
    let mut requested = expand_path_input(query)?;
    if !requested.is_absolute() {
        requested = resolve_named_folder_path(query)?;
    }

    match std::fs::metadata(&requested) {
        Ok(metadata) if metadata.is_dir() => {
            return Some(list_directory(&requested, None, limit));
        }
        Ok(metadata) if metadata.is_file() => {
            return Some(Ok(path_entry(&requested).into_iter().collect()));
        }
        Ok(_) => return Some(Ok(Vec::new())),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Some(Err(format!(
                "Could not access '{}': {error}",
                requested.display()
            )));
        }
        Err(_) => {}
    }

    let parent = requested.parent()?;
    match std::fs::metadata(parent) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Some(Ok(Vec::new())),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Some(Err(format!(
                "Could not access '{}': {error}",
                parent.display()
            )));
        }
        Err(_) => return Some(Ok(Vec::new())),
    }
    let needle = requested
        .file_name()
        .map(|name| name.to_string_lossy().trim().to_lowercase())
        .unwrap_or_default();
    Some(list_directory(parent, Some(&needle), limit))
}

fn list_directory(
    directory: &Path,
    needle: Option<&str>,
    limit: usize,
) -> Result<Vec<FileEntry>, String> {
    let children = std::fs::read_dir(directory)
        .map_err(|error| format!("Could not read '{}': {error}", directory.display()))?;
    let parent = directory.to_string_lossy().into_owned();
    let mut entries: Vec<BrowseCandidate> = Vec::with_capacity(limit);

    for child in children {
        let child = child.map_err(|error| {
            format!(
                "Could not finish reading '{}': {error}",
                directory.display()
            )
        })?;
        let name = child.file_name().to_string_lossy().trim().to_string();
        if name.is_empty() {
            continue;
        }
        let lower_name = name.to_lowercase();
        let is_directory = child.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        let score = match needle {
            Some(value) if !value.is_empty() => match target_score(value, &lower_name) {
                Some(score) => score,
                None => continue,
            },
            _ => 0,
        };
        let candidate = BrowseCandidate {
            score,
            lower_name,
            entry: FileEntry {
                name,
                path: child.path().to_string_lossy().into_owned(),
                parent: parent.clone(),
                is_directory,
                thumbnail: None,
            },
        };

        // Keep only the best `limit` entries while walking. This avoids
        // materializing/sorting millions of children in a large or remote
        // directory just to return twenty rows.
        let insertion =
            entries.partition_point(|existing| browse_cmp(existing, &candidate) == Ordering::Less);
        if insertion < entries.len() || entries.len() < limit {
            entries.insert(insertion, candidate);
            if entries.len() > limit {
                entries.pop();
            }
        }
    }

    Ok(entries
        .into_iter()
        .map(|candidate| candidate.entry)
        .collect())
}

struct BrowseCandidate {
    score: i32,
    lower_name: String,
    entry: FileEntry,
}

fn browse_cmp(left: &BrowseCandidate, right: &BrowseCandidate) -> Ordering {
    right
        .score
        .cmp(&left.score)
        .then_with(|| right.entry.is_directory.cmp(&left.entry.is_directory))
        .then_with(|| left.lower_name.cmp(&right.lower_name))
        .then_with(|| left.entry.path.cmp(&right.entry.path))
}

fn expand_path_input(query: &str) -> Option<PathBuf> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }

    let expanded = if let Some(rest) = trimmed.strip_prefix('%') {
        rest.find('%')
            .and_then(|end| {
                std::env::var(&rest[..end])
                    .ok()
                    .map(|value| format!("{value}{}", &rest[end + 1..]))
            })
            .unwrap_or_else(|| trimmed.to_string())
    } else if trimmed == "~" || trimmed.starts_with("~\\") || trimmed.starts_with("~/") {
        std::env::var("USERPROFILE")
            .ok()
            .map(|profile| format!("{profile}{}", &trimmed[1..]))
            .unwrap_or_else(|| trimmed.to_string())
    } else {
        trimmed.to_string()
    };

    Some(PathBuf::from(expanded))
}

/// A relative path whose first part names a user folder: "desktop/skills/"
/// browses the Desktop's "skills" folder. The first part matches a known
/// folder by its English name or its folder name (a known folder can be
/// redirected, for example to OneDrive), then a folder directly in the user
/// profile. Anything else is no path, and the query is a name search.
fn resolve_named_folder_path(query: &str) -> Option<PathBuf> {
    let (first, rest) = query.trim().split_once(['/', '\\'])?;
    let first = first.trim().to_lowercase();
    if first.is_empty() || first == "." || first == ".." || first.contains(':') {
        return None;
    }
    let locations = super::known_locations();
    let named = locations.iter().find(|(_, path, kind)| {
        *kind == first
            || path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().to_lowercase() == first)
    });
    let base = match named {
        Some((_, path, _)) => path.clone(),
        None => {
            let (_, profile, _) = locations.iter().find(|(_, _, kind)| *kind == "home")?;
            let child = profile.join(&first);
            if !child.is_dir() {
                return None;
            }
            child
        }
    };
    // One separator style, so listed paths read like Explorer's.
    Some(base.join(rest.replace('/', "\\")))
}

fn path_entry(path: &Path) -> Option<FileEntry> {
    let name = path.file_name()?.to_string_lossy().trim().to_string();
    if name.is_empty() {
        return None;
    }
    Some(FileEntry {
        name,
        path: path.to_string_lossy().into_owned(),
        parent: path
            .parent()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default(),
        is_directory: path.is_dir(),
        thumbnail: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::store::{FsNode, VolumeBackend, VolumeMeta};

    #[test]
    fn target_score_matches_unicode_by_char_not_utf8_bytes() {
        // 'é' is [0xC3, 0xA9]; 'à' is [0xC3, 0xA0]; '©' is [0xC2, 0xA9].
        // A byte-level subsequence falsely matched "é" inside "à©" because 0xC3 + 0xA9
        // appeared across two different code points.
        assert_eq!(target_score("é", "à©"), None);
        assert!(target_score("ün", "üxnx.txt").is_some());
    }

    #[test]
    fn a_star_is_a_wildcard_in_a_name_and_not_in_a_calculation() {
        assert_eq!(file_words("*.png"), ".png");
        assert_eq!(file_words("Report*.PDF"), "report .pdf");
        assert_eq!(file_words("12*8"), "12*8");
        assert_eq!(file_words("(3+4)*2.5"), "(3+4)*2.5");
        assert_eq!(file_words("notes"), "notes");
    }

    #[test]
    fn an_extension_in_the_query_ranks_files_of_that_type_first() {
        let score = |name: &str| name_score(name, false, &["report", "pdf"], "report pdf").unwrap();
        assert!(score("report-2026.pdf") > score("report-to-pdf") + DIRECTORY_BONUS);
        assert!(score("annual-report.pdf") > score("pdf-report-template.docx"));
        // One word stays as it was: "pdf" is a name, not a type.
        let one = |name: &str| name_score(name, false, &["pdf"], "pdf").unwrap();
        assert!(one("pdf-tools") > one("report.pdf"));
    }

    #[test]
    fn find_bytes_finds_the_first_place() {
        let texts = ["", "a", "ab", "aab", "report", "a-report-report.pdf", "aaaaaaaaaaaaaaaaaaaaab", "xx\u{1}a\u{1}b", "éa-é.txt"];
        for text in texts {
            for needle in ["", "a", "b", "ab", "aab", "report", "port.", "\u{1}", "é", "é.t", "txt", "zz"] {
                assert_eq!(find_bytes(text.as_bytes(), needle.as_bytes()), text.find(needle), "{needle:?} in {text:?}");
            }
        }
        // Every place, also around the eight that it compares at a time.
        for length in 0..40 {
            for place in 0..=length {
                let text = format!("{}needle{}", "n".repeat(place), "e".repeat(length - place));
                assert_eq!(find_bytes(text.as_bytes(), b"needle"), text.find("needle"));
                assert_eq!(find_bytes(text.as_bytes(), b"nex"), None);
            }
        }
    }

    #[test]
    fn a_program_comes_before_what_its_build_left() {
        let order = |names: &[(&str, i32)]| {
            let row = |&(name, score): &(&str, i32)| CandidateEntry {
                id: 0,
                display_path: format!("C:\\{name}"),
                lower_name: name.into(),
                is_directory: false,
                score,
            };
            let mut rows: Vec<CandidateEntry> = names.iter().map(row).collect();
            programs_first(&mut rows);
            rows.into_iter().map(|row| row.lower_name).collect::<Vec<_>>()
        };
        // The other rows keep their places, also between the two.
        assert_eq!(
            order(&[("tool.d", 9_500), ("tool.rs", 9_500), ("tool.exe", 9_500), ("tool.pdb", 9_500)]),
            ["tool.exe", "tool.rs", "tool.d", "tool.pdb"]
        );
        // Prefix matches differ by the length of the extension.
        assert_eq!(
            order(&[("tool-a.d", 3_992), ("tool-b.c", 3_992), ("tool-a.lnk", 3_990), ("tool-a.exe", 3_990)]),
            ["tool-a.lnk", "tool-b.c", "tool-a.exe", "tool-a.d"]
        );
        // Another name, another place, no program: nothing moves.
        for names in [
            [("tool.d", 9_500), ("tools.exe", 9_000)],
            [("tool.d", 9_500), ("tool.exe", 8_900)],
            [("tool.d", 9_500), ("tool.rlib", 9_500)],
            [("tool.rs", 9_500), ("tool.exe", 9_500)],
        ] {
            assert_eq!(order(&names), names.map(|(name, _)| name));
        }
    }

    #[test]
    fn a_page_is_full_while_there_are_more_rows() {
        let folder = |record, name: String| FsNode {
            record,
            seq: 1,
            parent_record: 5,
            name,
            is_dir: true,
            excluded: false,
            link: false,
        };
        let file = |record, parent_record, name: &str| FsNode {
            parent_record,
            is_dir: false,
            ..folder(record, name.to_owned())
        };
        let mut nodes = Vec::new();
        for at in 0..50 {
            nodes.push(folder(100 + at, format!("folder-{at}")));
            nodes.push(file(200 + at, 100 + at, "tool.d"));
            // The same file with two records.
            nodes.extend([file(300 + at, 100 + at, "notes.txt"), file(400 + at, 100 + at, "notes.txt")]);
        }
        nodes.push(file(500, 100, "tool.exe"));
        let store = FileStore::new();
        store.replace_volume(
            VolumeMeta {
                volume_id: "c".into(),
                mount_path: "C:\\".into(),
                root_record: 5,
                backend: VolumeBackend::Journal,
                journal_id: 1,
                next_usn: 1,
                exclusions: 0,
            },
            nodes,
        );
        let page = |query: &str, limit| ranked_rows(&store, query, limit, &|| false);
        for (limit, rows) in [(1, 1), (30, 30), (49, 49), (50, 50), (60, 50)] {
            let paths: std::collections::HashSet<String> =
                page("notes", limit).into_iter().map(|row| row.display_path).collect();
            assert_eq!(paths.len(), rows, "different files on a page of {limit}");
        }
        // The program comes first, though 50 shorter names are before it.
        for query in ["tool", "too"] {
            let rows = page(query, 30);
            assert_eq!((rows.len(), rows[0].lower_name.as_str()), (30, "tool.exe"), "{query}");
        }
    }

    #[test]
    fn folder_penalty_hint_matches_path_penalty_for_every_needle() {
        for &(needle, expected) in LOCATION_PENALTIES {
            let path = format!("C:{needle}");
            let inner = &needle[1..needle.len() - 1];
            let tail = inner.rsplit('\\').next().unwrap();
            let resolved = match folder_penalty_hint(tail, 0) {
                FolderPenalty::Unchanged => 0,
                FolderPenalty::Exact(value) => value,
                FolderPenalty::NeedFullPath => path_penalty(&path, ""),
            };
            assert_eq!(resolved, expected, "needle {needle}");
        }
        assert_eq!(folder_penalty_hint("documents", 0), FolderPenalty::Unchanged);
        assert_eq!(folder_penalty_hint("windows", 700), FolderPenalty::Unchanged);
        assert_eq!(folder_penalty_hint("windows", 200), FolderPenalty::Exact(600));
        assert_eq!(folder_penalty_hint("temp", 200), FolderPenalty::NeedFullPath);
        assert_eq!(folder_penalty_hint("temp", 600), FolderPenalty::Unchanged);
    }
}
