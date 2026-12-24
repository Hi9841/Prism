//! Offline bench and result dump of the file search on a copy of an index
//! snapshot. It opens no window and starts no watcher.
//!
//! `search_bench queries <snapshot> <count> <queries.txt> [typos]` makes a query
//! set from the names in the snapshot (private: keep it out of the repository),
//! of all kinds or with typing errors only.
//! `search_bench dump <snapshot> <queries.txt> <out.txt> [limit]` writes the
//! ranked rows of each query, without a check that they exist on disk, so that
//! two builds can be compared line by line.
//! `search_bench typing <snapshot> [rounds]` measures typed words key by key,
//! `search_bench times <snapshot> <queries.txt> [step]` each query of a file,
//! `search_bench cold <snapshot>` some keys after a rest: the pages of the
//! process are out of its working set.
//! `search_bench convert <snapshot> <folder>` saves the index in today's format.

use std::io::Write;
use std::path::Path;
use std::time::Instant;

use prism_core::catalog::search::ranked_rows;
use prism_core::catalog::store::FileStore;
use prism_core::catalog::types::CandidateEntry;

/// The rows that the palette asks for first.
const PAGE: usize = 30;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn K32EmptyWorkingSet(process: isize) -> i32;
    fn K32GetProcessMemoryInfo(process: isize, counters: *mut [u64; 9], size: u32) -> i32;
    fn GetCurrentProcess() -> isize;
    fn QueryProcessCycleTime(process: isize, cycles: *mut u64) -> i32;
}

/// CPU cycles of all threads of this process.
fn cycles() -> u64 {
    let mut cycles = 0;
    // SAFETY: a valid out pointer.
    unsafe { QueryProcessCycleTime(GetCurrentProcess(), &mut cycles) };
    cycles
}

/// The rows of a query as the palette gets them, without the disk checks.
fn ranked(store: &FileStore, text: &str, limit: usize) -> Vec<CandidateEntry> {
    if text.trim().chars().count() < 2 {
        return Vec::new();
    }
    ranked_rows(store, text.trim(), limit, &|| false)
}

/// Takes all pages of this process out of its working set, as Windows does with
/// a program that rests.
fn empty_working_set() {
    // SAFETY: a handle of this process.
    unsafe { K32EmptyWorkingSet(GetCurrentProcess()) };
}

fn page_faults() -> u32 {
    let mut counters = [0u64; 9];
    // SAFETY: `PROCESS_MEMORY_COUNTERS` is 72 bytes; the second number is the faults.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, 72) };
    (counters[0] >> 32) as u32
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit.max(1) as u64) as usize
    }
}

/// `word` with `errors` typing errors.
fn misspell(word: &str, errors: usize, rng: &mut Rng) -> String {
    let mut chars: Vec<char> = word.chars().collect();
    for _ in 0..errors {
        let at = rng.below(chars.len());
        let letter = char::from(b'a' + rng.below(26) as u8);
        match rng.below(4) {
            0 => {
                chars.remove(at);
            }
            1 => chars.insert(at, letter),
            2 => chars[at] = letter,
            _ if at + 1 < chars.len() => chars.swap(at, at + 1),
            _ => {}
        }
    }
    chars.into_iter().collect()
}

/// One generated query of `kind`, made from a real name.
fn generate(kind: usize, name: &str, rng: &mut Rng) -> Option<String> {
    let chars: Vec<char> = name.chars().collect();
    let text = |chars: &[char]| chars.iter().collect::<String>();
    let (stem, extension) = name.rsplit_once('.').map_or((name, None), |(stem, extension)| (stem, Some(extension)));
    let extension = extension.filter(|extension| (1..6).contains(&extension.len()));
    let words: Vec<&str> = name.split([' ', '-', '_', '.']).filter(|word| word.chars().count() >= 2).collect();
    let word = (!words.is_empty()).then(|| words[rng.below(words.len())]);
    match kind {
        0 => Some(name.to_owned()),
        1 => Some(stem.to_owned()),
        2 => Some(text(&chars[..chars.len().min(2 + rng.below(8))])),
        3 => word.map(str::to_owned),
        4 => {
            let start = rng.below(chars.len());
            Some(text(&chars[start..chars.len().min(start + 2 + rng.below(8))]))
        }
        5 if words.len() >= 2 => {
            let (first, second) = (rng.below(words.len()), rng.below(words.len()));
            (first != second).then(|| format!("{} {}", words[first], words[second]))
        }
        6 => extension.map(|extension| match rng.below(4) {
            0 => format!("*.{extension}"),
            1 => format!(".{extension}"),
            2 => extension.to_owned(),
            _ => format!("{} {extension}", word.unwrap_or("a")),
        }),
        7 => extension.zip(word).map(|(extension, word)| {
            let end = 2 + rng.below(4);
            format!("{}*.{extension}", word.chars().take(end).collect::<String>())
        }),
        8 | 9 => word.filter(|word| word.chars().count() >= 4).map(|word| {
            let errors = if word.chars().count() >= 8 { 1 + rng.below(2) } else { 1 };
            misspell(word, errors, rng)
        }),
        10 => (chars.len() >= 5).then(|| {
            let end = chars.len().min(5 + rng.below(12));
            misspell(&text(&chars[..end]), 1, rng)
        }),
        11 if words.len() >= 2 => {
            (words[0].chars().count() >= 4).then(|| format!("{} {}", misspell(words[0], 1, rng), words[1]))
        }
        12 => Some(text(&chars[..chars.len().min(2)])),
        13 => {
            // Scattered letters in order.
            let mut picked = vec![chars[0]];
            picked.extend(chars[1..].iter().filter(|_| rng.below(3) == 0).take(8));
            (picked.len() >= 3).then(|| text(&picked))
        }
        14 => Some((0..3 + rng.below(8)).map(|_| char::from(b'a' + rng.below(26) as u8)).collect()),
        15 if words.len() >= 3 => Some(format!("{} {} {}", words[0], words[1], words[2])),
        _ => None,
    }
}

fn make_queries(store: &FileStore, count: usize, kinds: std::ops::Range<usize>) -> Vec<String> {
    let mut names: Vec<String> = store
        .paths_below("")
        .iter()
        .filter_map(|(path, _)| path.rsplit('\\').next())
        .map(str::to_lowercase)
        .collect();
    // Names by entry (a name with many copies comes often), then by name.
    let entries = names.len();
    let mut distinct = names.clone();
    distinct.sort_unstable();
    distinct.dedup();
    let foreign: Vec<String> = distinct.iter().filter(|name| !name.is_ascii()).cloned().collect();
    names.extend(distinct);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut queries = std::collections::BTreeSet::new();
    let mut kind = 0;
    while queries.len() < count {
        let name = match rng.below(10) {
            0 if !foreign.is_empty() => &foreign[rng.below(foreign.len())],
            1..=5 => &names[rng.below(entries)],
            _ => &names[entries + rng.below(names.len() - entries)],
        };
        if let Some(query) = generate(kinds.start + kind % kinds.len(), name, &mut rng) {
            let query = query.trim();
            // A path is browsed, not searched.
            if !query.is_empty() && !query.contains(['\\', '/', '\n', '\r', '\t']) {
                queries.insert(query.to_owned());
            }
        }
        kind += 1;
    }
    queries.into_iter().collect()
}

/// Typed texts: words that exist, words with an error, several words.
const TYPED: &[&str] = &[
    "report", "invoice 2026", "readme.md", "visual studio code", "notepad", "screenshot", "cargo.toml",
    "package.json", "chrome", "index.html", "settings json", "control panel", "bluetooth", "report pdf",
    "chorme", "documnets", "progam files", "*.pdf", "music", "zqxjkv",
];

fn typing(store: &FileStore, rounds: usize) {
    let keys: Vec<&str> = TYPED
        .iter()
        .flat_map(|text| (2..=text.len()).map(move |end| &text[..end]))
        .filter(|text| !text.ends_with(' '))
        .collect();
    let mut least = vec![(f64::MAX, u64::MAX); keys.len()];
    for _ in 0..rounds {
        for (key, least) in keys.iter().zip(&mut least) {
            let (started, before) = (Instant::now(), cycles());
            std::hint::black_box(ranked(store, key, PAGE));
            least.0 = least.0.min(started.elapsed().as_secs_f64() * 1e6);
            least.1 = least.1.min(cycles() - before);
        }
    }
    for (key, (time, cycles)) in keys.iter().zip(&least) {
        println!("{key:<22}{time:>9.1} us{:>9} kcycles", cycles / 1_000);
    }
    let mut times: Vec<f64> = least.iter().map(|least| least.0).collect();
    let mut costs: Vec<u64> = least.iter().map(|least| least.1).collect();
    times.sort_by(f64::total_cmp);
    costs.sort_unstable();
    let (count, middle) = (keys.len(), keys.len() / 2);
    println!(
        "{count} keys, best of {rounds}: median {:.1} us, mean {:.1} us, worst {:.1} us; \
         cycles of all threads: median {} k, mean {} k",
        times[middle],
        times.iter().sum::<f64>() / count as f64,
        times[count - 1],
        costs[middle] / 1_000,
        costs.iter().sum::<u64>() / count as u64 / 1_000,
    );
}

fn main() {
    const USAGE: &str = "usage: search_bench queries|dump|typing|times|cold|convert <snapshot> ...";
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |at: usize, default: usize| args.get(at).map_or(default, |text| text.parse().expect("a number"));
    let store = FileStore::load_fast(Path::new(args.get(1).expect(USAGE))).expect("load the snapshot");
    match args[0].as_str() {
        "queries" => {
            let kinds = if args.get(4).is_some_and(|only| only == "typos") { 8..12 } else { 0..16 };
            let queries = make_queries(&store, number(2, 4_000), kinds);
            std::fs::write(args.get(3).expect(USAGE), queries.join("\n")).expect("write the queries");
        }
        "dump" => {
            let queries = std::fs::read_to_string(args.get(2).expect(USAGE)).expect("read the queries");
            let mut out = std::io::BufWriter::new(std::fs::File::create(args.get(3).expect(USAGE)).expect("create"));
            for query in queries.lines() {
                writeln!(out, "### {query}").expect("write");
                for row in ranked(&store, query, number(4, PAGE)) {
                    writeln!(out, "{}\t{}\t{}", row.score, u8::from(row.is_directory), row.display_path).expect("write");
                }
            }
        }
        "convert" => {
            // Into a folder; the name of the file ends with the pointer file.
            let (path, bytes) = store.save_and_map_in(Path::new(args.get(2).expect(USAGE))).expect("save");
            println!("{} ({bytes} bytes)", path.display());
        }
        "cold" => {
            for text in ["re", "report", "in", "invoice 2026", "vi", "visual studio code", "no", "notepad", "chorme", "*.pdf"] {
                let mut least = (f64::MAX, u32::MAX);
                for _ in 0..7 {
                    empty_working_set();
                    let (started, before) = (Instant::now(), page_faults());
                    std::hint::black_box(ranked(&store, text, PAGE));
                    least.0 = least.0.min(started.elapsed().as_secs_f64() * 1e6);
                    least.1 = least.1.min(page_faults() - before);
                }
                println!("{text:<20} {:>8.0} us {:>6} page faults ({} KB)", least.0, least.1, least.1 * 4);
            }
        }
        "times" => {
            // Every `step`th query: microseconds and kilocycles, the least of three runs.
            let queries = std::fs::read_to_string(args.get(2).expect(USAGE)).expect("read the queries");
            for query in queries.lines().step_by(number(3, 7)) {
                let mut least = (f64::MAX, u64::MAX);
                for _ in 0..3 {
                    let (started, before) = (Instant::now(), cycles());
                    std::hint::black_box(ranked(&store, query, PAGE));
                    least.0 = least.0.min(started.elapsed().as_secs_f64() * 1e6);
                    least.1 = least.1.min(cycles() - before);
                }
                println!("{:.1}\t{}\t{query}", least.0, least.1 / 1_000);
            }
        }
        "typing" => typing(&store, number(2, 15)),
        _ => panic!("{USAGE}"),
    }
}
