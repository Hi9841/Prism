//! Offline audit of Phase 1 on a copy of a real data folder: the answers over a
//! large generated query set (to compare two builds), the cost of a keystroke,
//! and the heap of each index.
//!
//! `phase1_audit <data folder> dump <out.tsv>`  one line per query: the query, a hash of the answer
//! `phase1_audit <data folder> show <query> [query ...]`  the answers as JSON
//! `phase1_audit <data folder> bench [reps]`  CPU cycles and allocations per keystroke
//! `phase1_audit <data folder> heap`  live bytes and blocks of each index
//! `phase1_audit <data folder> around`  what else a keystroke asks of the backend, on this PC now
//!
//! The data folder holds copies of `apps.json` and `launch-counts.json`. The
//! tools and the settings come from this PC. The query set holds real names:
//! keep a dump out of the repository.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use prism_core::apps::AppEntry;
use prism_core::query::{self, AppList, IntentStore, LaunchStore, OpenWindow};

struct Counting;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED: AtomicU64 = AtomicU64::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BLOCKS: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED.fetch_add(layout.size() as u64, Ordering::Relaxed);
        LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        LIVE_BLOCKS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        LIVE_BLOCKS.fetch_sub(1, Ordering::Relaxed);
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct Data {
    apps: AppList,
    windows: Vec<OpenWindow>,
    intents: IntentStore,
    launches: LaunchStore,
}

fn load_apps(folder: &str) -> Vec<AppEntry> {
    let text = std::fs::read_to_string(PathBuf::from(folder).join("apps.json")).expect("apps.json");
    let mut value: serde_json::Value = serde_json::from_str(&text).expect("apps.json is JSON");
    let mut apps: Vec<AppEntry> = serde_json::from_value(value["apps"].take()).expect("apps");
    prism_core::apps::merge_packaged_executables(&mut apps);
    apps
}

fn load(folder: &str) -> Data {
    let launches = LaunchStore::new();
    launches.set_path(PathBuf::from(folder).join("launch-counts.json"));
    prism_core::settings_index::warm();
    prism_core::windows_tools::warm();
    let windows = [
        ("Inbox - Google Chrome", "chrome.exe"),
        ("general - Discord", "Discord.exe"),
        ("mod.rs - prism - Visual Studio Code", "Code.exe"),
        ("Spotify Premium", "Spotify.exe"),
        ("pwsh in prism", "wezterm-gui.exe"),
    ]
    .iter()
    .enumerate()
    .map(|(index, (title, process))| OpenWindow {
        hwnd: index as i64 + 1,
        title: (*title).into(),
        process_name: (*process).into(),
    })
    .collect();
    Data { apps: AppList::new(load_apps(folder)), windows, intents: IntentStore::new(), launches }
}

impl Data {
    fn answer(&self, text: &str) -> query::Phase1Response {
        query::phase1(text, &self.apps, &self.windows, &self.intents, &self.launches)
    }
}

/// Texts that people could type for the entries of the indexes, right and wrong.
fn queries(data: &Data) -> Vec<String> {
    let mut titles: BTreeSet<String> = data.apps.iter().map(|app| app.name.clone()).collect();
    let mut keywords: BTreeSet<String> = data.apps.iter().flat_map(|app| app.keywords.clone()).collect();
    for tool in prism_core::windows_tools::cached().expect("tools").iter() {
        titles.insert(tool.title().to_string());
        keywords.extend(tool.keywords().lines().map(str::to_string));
    }
    for setting in prism_core::settings_index::cached().expect("settings").iter() {
        titles.insert(setting.title().to_string());
        keywords.extend(setting.keywords().lines().map(str::to_string));
    }
    let mut out = BTreeSet::new();
    let head = |text: &str, count: usize| text.chars().take(count).collect::<String>();
    for title in &titles {
        for count in 1..=14 {
            out.insert(head(title, count));
        }
        let words: Vec<&str> = title.split_whitespace().collect();
        let initials: String = words.iter().filter_map(|word| word.chars().next()).collect();
        for count in 2..=initials.chars().count() {
            out.insert(head(&initials, count));
        }
        out.insert(title.replace([' ', '-', '.', '&'], ""));
        for (index, word) in words.iter().enumerate().take(6) {
            for count in [1, 2, 3, 5, 8, 40] {
                out.insert(head(word, count));
            }
            if let Some(next) = words.get(index + 1) {
                out.insert(format!("{next} {word}"));
                out.insert(format!("{} {}", head(word, 2), head(next, 3)));
                out.insert(format!("{} {}", head(next, 3), head(word, 1)));
                out.insert(format!("{}{}", head(word, 1), next));
            }
            let letters: Vec<char> = word.to_lowercase().chars().collect();
            if letters.len() >= 4 {
                let middle = letters.len() / 2;
                let mut swapped = letters.clone();
                swapped.swap(middle, middle - 1);
                out.insert(swapped.iter().collect());
                let mut first = letters.clone();
                first.swap(0, 1);
                out.insert(first.iter().collect());
                let mut wrong = letters.clone();
                wrong[middle] = 'x';
                out.insert(wrong.iter().collect());
                let mut missing = letters.clone();
                missing.remove(middle);
                out.insert(missing.iter().collect());
                let mut two = missing.clone();
                two.insert(1, letters[0]);
                out.insert(format!("{} {}", two.iter().collect::<String>(), words[0]));
            }
        }
    }
    for keyword in &keywords {
        out.insert(head(keyword, 40));
        for word in keyword.split_whitespace().take(3) {
            out.insert(head(word, 4));
        }
        if let Some((first, rest)) = keyword.split_once(' ') {
            out.insert(format!("{} {}", head(rest, 4), head(first, 3)));
        }
    }
    for text in [
        "", " ", "-", "--", "a-", "-a", ".net", "c++", "+", "++", "c#", "7-zip", "7 zip", "7", "wi fi", "wi-fi", "WiFi",
        "w ifi", "\u{e9}", "\u{c9}diteur", "\u{5d4}\u{5d2}\u{5d3}", "\u{130}", "stra\u{df}e", "a b c d e f g", "e", "ee",
        "shut down", "my eyes hurt", "kill the audio", "a.b", "x64", "(x86)", "node.js", "%", "a%", "\\", "c:\\", "'", "it's",
    ] {
        out.insert(text.to_string());
    }
    // Every pair of letters, and a fixed set of random texts.
    for first in 'a'..='z' {
        out.insert(first.to_string());
        for second in 'a'..='z' {
            out.insert(format!("{first}{second}"));
        }
    }
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..6_000 {
        let mut text = String::new();
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..next() % 7 + 1 {
            text.push(b"etaoinshrdlucmfwypvbgkjqxz 0127.-"[(next() % 33) as usize] as char);
        }
        out.insert(text);
    }
    out.into_iter().collect()
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3))
}

fn dump(data: &Data, out: &str) {
    let queries = queries(data);
    let threads = 8;
    let chunk = queries.len().div_ceil(threads);
    let parts: Vec<String> = std::thread::scope(|scope| {
        let runs: Vec<_> = queries
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    let mut lines = String::new();
                    for text in part {
                        let answer = serde_json::to_string(&data.answer(text)).expect("JSON");
                        let _ = writeln!(lines, "{text}\t{:016x}", fnv(answer.as_bytes()));
                    }
                    lines
                })
            })
            .collect();
        runs.into_iter().map(|run| run.join().expect("a dump thread")).collect()
    });
    let text = parts.concat();
    println!("{} queries, {} hits hash {:016x}", queries.len(), text.lines().count(), fnv(text.as_bytes()));
    std::fs::write(out, text).expect("write the dump");
}

/// Typed texts of the bench: every prefix of each is one keystroke.
const TYPED: &[&str] = &[
    "visual studio code", "notepad", "control panel", "bluetooth", "report pdf", "chorme", "display settings", "tm",
    "calculator", "zzqx",
];

fn cycles() -> u64 {
    let mut cycles = 0;
    let thread = unsafe { windows::Win32::System::Threading::GetCurrentThread() };
    let _ = unsafe { windows::Win32::System::WindowsProgramming::QueryThreadCycleTime(thread, &mut cycles) };
    cycles
}

fn bench(data: &Data, reps: usize) {
    let queries: Vec<&str> = TYPED
        .iter()
        .flat_map(|text| (1..=text.len()).map(move |end| &text[..end]))
        .filter(|text| !text.ends_with(' '))
        .collect();
    // The clock rate of the counter, to print microseconds too.
    let (started, before) = (std::time::Instant::now(), cycles());
    while started.elapsed().as_millis() < 60 {
        black_box(data.answer("e"));
    }
    let per_us = (cycles() - before) as f64 / (started.elapsed().as_secs_f64() * 1e6);
    let mut rows: Vec<(u64, u64, u64, u64, &str)> = Vec::new();
    for text in &queries {
        let mut times: Vec<u64> = (0..reps)
            .map(|_| {
                let before = cycles();
                black_box(data.answer(text));
                cycles() - before
            })
            .collect();
        times.sort_unstable();
        let (count, bytes) = (ALLOCATIONS.load(Ordering::Relaxed), ALLOCATED.load(Ordering::Relaxed));
        let answer = data.answer(text);
        let (count, bytes) =
            (ALLOCATIONS.load(Ordering::Relaxed) - count, ALLOCATED.load(Ordering::Relaxed) - bytes);
        black_box(answer);
        rows.push((times[0], times[reps / 2], count, bytes, text));
    }
    for (least, median, count, bytes, text) in &rows {
        println!("{text:<20} {:8.1} us {:8.1} us {count:6} allocations {bytes:8} bytes", *least as f64 / per_us, *median as f64 / per_us);
    }
    let mut least: Vec<u64> = rows.iter().map(|row| row.0).collect();
    let mut median: Vec<u64> = rows.iter().map(|row| row.1).collect();
    let sum = |values: &[u64]| values.iter().sum::<u64>() as f64 / values.len() as f64;
    println!(
        "{} keystrokes, {reps} runs each: mean {:.1} us least, {:.1} us median ({:.0} and {:.0} kcycles); {:.0} allocations, {:.0} bytes a key",
        rows.len(), sum(&least) / per_us, sum(&median) / per_us, sum(&least) / 1e3, sum(&median) / 1e3,
        rows.iter().map(|row| row.2).sum::<u64>() as f64 / rows.len() as f64,
        rows.iter().map(|row| row.3).sum::<u64>() as f64 / rows.len() as f64,
    );
    least.sort_unstable();
    median.sort_unstable();
    println!("the median key: {:.1} us least, {:.1} us median", least[least.len() / 2] as f64 / per_us, median[median.len() / 2] as f64 / per_us);
}

fn heap(folder: &str) {
    let live = || (LIVE_BYTES.load(Ordering::Relaxed), LIVE_BLOCKS.load(Ordering::Relaxed));
    let mut last = live();
    let mut report = |name: &str| {
        let now = live();
        println!("{name:<28} {:>10} bytes {:>7} blocks", now.0 as isize - last.0 as isize, now.1 as isize - last.1 as isize);
        last = live();
    };
    let apps = load_apps(folder);
    report("apps (entries)");
    let apps = AppList::new(apps);
    report("apps (search keys)");
    prism_core::settings_index::warm();
    report("settings index");
    prism_core::windows_tools::warm();
    report("windows tools");
    let launches = LaunchStore::new();
    launches.set_path(PathBuf::from(folder).join("launch-counts.json"));
    report("launch counts");
    black_box((&apps, &launches));
}

fn around() {
    let time = |name: &str, run: &dyn Fn()| {
        let mut times: Vec<f64> = (0..60)
            .map(|_| {
                let started = std::time::Instant::now();
                run();
                started.elapsed().as_secs_f64() * 1e6
            })
            .collect();
        times.sort_by(f64::total_cmp);
        println!("{name:<44} {:8.1} us least {:8.1} us median", times[0], times[30]);
    };
    println!("{} open windows", query::list_open_windows().len());
    time("list the open windows", &|| drop(black_box(query::list_open_windows())));
    time("the open windows of the last second", &|| drop(black_box(query::recent_open_windows())));
    time("power plans, a query that names one", &|| drop(black_box(prism_core::power::search("power plan"))));
    time("power plans, a query that names none", &|| drop(black_box(prism_core::power::search("visual st"))));
}

fn main() {
    const USAGE: &str = "usage: phase1_audit <data folder> dump|show|bench|heap|around ...";
    let args: Vec<String> = std::env::args().skip(1).collect();
    let folder = args.first().expect(USAGE);
    match args.get(1).expect(USAGE).as_str() {
        "dump" => dump(&load(folder), args.get(2).expect("out.tsv")),
        "show" => {
            let data = load(folder);
            for text in &args[2..] {
                println!("{}", serde_json::to_string_pretty(&data.answer(text)).expect("JSON"));
            }
        }
        "bench" => bench(&load(folder), args.get(2).map_or(41, |reps| reps.parse().expect("reps is a number"))),
        "heap" => heap(folder),
        "around" => around(),
        _ => panic!("{USAGE}"),
    }
}
