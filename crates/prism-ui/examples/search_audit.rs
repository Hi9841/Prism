//! Offline audit of the typed-query path: Phase 1, the file search, and the
//! section policy, on copies of a real data folder. It opens no window, starts
//! no watcher, and reads the disk only to check that file results exist.
//!
//! `search_audit <data folder> show <query> [query ...]`
//! `search_audit <data folder> files <rows> <query> [query ...]`
//! `search_audit <data folder> judge <cases.tsv> [out.tsv]`
//! `search_audit <data folder> bench [reps]`
//!
//! The data folder holds copies of `apps.json`, `launch-counts.json` and the
//! file index snapshot (`file-index.*`). A case line is `query<TAB>title of the
//! row that must be first` (`a|b` accepts either). `show` prints the list with
//! its file results, and says when they change the first row.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use prism_core::apps::AppEntry;
use prism_core::catalog::FileIndex;
use prism_core::query::{self, AppList, IntentStore, LaunchStore, OpenWindow, Phase1Response};
use prism_ui::features::palette::apps::PaletteApps;
use prism_ui::features::palette::phase1::Phase1Rows;
use prism_ui::features::palette::sections::{
    BuiltSections, PaletteSources, build_sections, file_row, quick_access_palette_item,
};
use prism_ui::lib::types::{FileEntry, PaletteItem, QuickAccessEntry};

/// The files that the palette asks for first.
const FILE_LIMIT: usize = 50;

struct Data {
    apps: Arc<AppList>,
    visible: PaletteApps,
    quick: Vec<Rc<PaletteItem>>,
    windows: Vec<OpenWindow>,
    launches: LaunchStore,
    intents: IntentStore,
    files: FileIndex,
}

fn load(folder: &str) -> Data {
    let folder = PathBuf::from(folder);
    let text = std::fs::read_to_string(folder.join("apps.json")).expect("apps.json");
    let mut value: serde_json::Value = serde_json::from_str(&text).expect("apps.json is JSON");
    let mut apps: Vec<AppEntry> = serde_json::from_value(value["apps"].take()).expect("apps");
    // The copy can be from before the scan did this.
    prism_core::apps::merge_packaged_executables(&mut apps);
    let apps = Arc::new(AppList::new(apps));
    let visible = PaletteApps::new(apps.clone());
    let launches = LaunchStore::new();
    launches.set_path(folder.join("launch-counts.json"));
    let files = FileIndex::default();
    files.init(&folder);
    prism_core::settings_index::warm();
    prism_core::windows_tools::warm();
    let quick = [
        ("Home", "home"),
        ("Desktop", "desktop"),
        ("Downloads", "downloads"),
        ("Documents", "documents"),
        ("Pictures", "pictures"),
        ("Music", "music"),
        ("Videos", "videos"),
    ]
    .iter()
    .map(|(name, kind)| {
        let path = format!("C:\\Users\\demo\\{name}");
        Rc::new(quick_access_palette_item(&QuickAccessEntry { name: (*name).into(), path, kind: (*kind).into() }))
    })
    .collect();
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
    Data { apps, visible, quick, windows, launches, intents: IntentStore::new(), files }
}

impl Data {
    fn phase1(&self, text: &str) -> Phase1Response {
        query::phase1(text, &self.apps, &self.windows, &self.intents, &self.launches)
    }

    fn files(&self, text: &str) -> Vec<FileEntry> {
        let generation = self.files.begin_search();
        self.files.search_with_generation(text, Some(FILE_LIMIT), generation).items
    }

    /// The list for a query, from the replies.
    fn sections(&self, text: &str, phase1: &Phase1Response, files: Option<&[FileEntry]>) -> BuiltSections {
        let files = files.map(rows_of);
        self.rebuild(text, &Phase1Rows::new(phase1.clone()), files.as_deref())
    }

    /// What one `rebuild` does for a query. The rows of the replies are there already.
    fn rebuild(&self, text: &str, phase1: &Phase1Rows, files: Option<&[Rc<PaletteItem>]>) -> BuiltSections {
        let normalized = text.trim().to_lowercase();
        build_sections(&PaletteSources {
            query: text,
            apps: &self.visible,
            quick_items: &self.quick,
            quick_access_collapsed: false,
            app_groups: &[],
            section_order: None,
            pinned_app_ids: &[],
            history: &[],
            existing_history_paths: &HashSet::new(),
            file_thumbnail: &|_| None,
            file_rows: files.unwrap_or(&[]),
            file_result_query: if files.is_some() { &normalized } else { "" },
            file_path_browse: false,
            files_busy: files.is_none(),
            files_error: false,
            file_indexing: Some(false),
            file_index_ready: Some(true),
            phase1: Some(phase1),
            power_plans: &[],
        })
    }
}

fn rows_of(files: &[FileEntry]) -> Vec<Rc<PaletteItem>> {
    files.iter().map(|file| Rc::new(file_row(file))).collect()
}

fn first_title(built: &BuiltSections) -> &str {
    built.flat_items.first().map_or("(nothing)", |item| item.title.as_str())
}

/// The first `count` rows as "section: title".
fn top(built: &BuiltSections, count: usize) -> Vec<String> {
    built
        .sections
        .iter()
        .flat_map(|section| section.items.iter().map(move |item| format!("{}: {}", section.id, item.title)))
        .take(count)
        .collect()
}

fn show(data: &Data, text: &str) {
    let phase1 = data.phase1(text);
    let files = data.files(text);
    let least = |run: &dyn Fn()| {
        let time = |_| {
            let started = Instant::now();
            run();
            started.elapsed().as_micros()
        };
        (0..20).map(time).min().unwrap_or(0)
    };
    let phase1_us = least(&|| {
        std::hint::black_box(data.phase1(text));
    });
    let files_us = least(&|| {
        std::hint::black_box(data.files(text));
    });
    println!("\n### {text:?} (phase 1 {phase1_us} us, files {files_us} us)");
    let early = data.sections(text, &phase1, None);
    let late = data.sections(text, &phase1, Some(&files));
    if first_title(&early) != first_title(&late) {
        println!("  (first row before the files: {})", first_title(&early));
    }
    let mut scores: HashMap<&str, i32> = HashMap::new();
    for hit in phase1.windows.iter().chain(&phase1.apps).chain(&phase1.actions) {
        scores.insert(&hit.id, hit.score);
    }
    for section in &late.sections {
        println!("  [{}]", section.id);
        for item in section.items.iter().take(6) {
            let score = scores.get(item.id.as_str()).map_or(String::new(), |score| format!(" ({score})"));
            println!("    {}{score}  {}", item.title, item.subtitle.clone().unwrap_or_default());
        }
        if section.items.len() > 6 {
            println!("    ... {} more", section.items.len() - 6);
        }
    }
}

/// Every file row of a query, to compare two builds line by line.
fn list_files(data: &Data, rows: usize, text: &str) {
    println!("### {text}");
    let generation = data.files.begin_search();
    for file in data.files.search_with_generation(text, Some(rows), generation).items {
        println!("{}", file.path);
    }
}

fn judge(data: &Data, cases: &str, out: Option<String>) {
    let text = std::fs::read_to_string(cases).expect("cases");
    let (mut total, mut first, mut third, mut moved, mut rows) = (0, 0, 0, 0, 0);
    let mut report = String::new();
    for line in text.lines().filter(|line| !line.starts_with('#') && !line.trim().is_empty()) {
        let (query, wanted) = line.split_once('\t').expect("query<TAB>title");
        let wanted: Vec<String> = wanted.split('|').map(str::to_lowercase).collect();
        let phase1 = data.phase1(query);
        let files = data.files(query);
        let early = data.sections(query, &phase1, None);
        let late = data.sections(query, &phase1, Some(&files));
        let place = late.flat_items.iter().position(|item| wanted.contains(&item.title.to_lowercase()));
        total += 1;
        first += usize::from(place == Some(0));
        third += usize::from(place.is_some_and(|place| place < 3));
        let jumped = !early.flat_items.is_empty() && first_title(&early) != first_title(&late);
        moved += usize::from(jumped);
        rows += phase1.apps.len() + phase1.actions.len();
        let place = place.map_or("-".into(), |place| (place + 1).to_string());
        let jump = if jumped { "jump" } else { "" };
        report += &format!("{query}\t{place}\t{jump}\t{}\n", top(&late, 3).join(" | "));
    }
    println!(
        "cases {total}: right row first {first}, in the first three {third}; \
         the files moved the first row {moved} times; {rows} app and action rows"
    );
    match out {
        Some(path) => std::fs::write(path, report).expect("write the report"),
        None => print!("{report}"),
    }
}

/// Typed texts of the bench: every prefix of each is one keystroke.
const TYPED: &[&str] = &["visual studio code", "notepad", "control panel", "bluetooth", "report pdf", "chorme"];

fn bench(data: &Data, reps: usize) {
    let queries: Vec<&str> = TYPED
        .iter()
        .flat_map(|text| (1..=text.len()).map(move |end| &text[..end]))
        .filter(|text| !text.ends_with(' '))
        .collect();
    // Other work on the PC only adds time. The least of a query's rounds is its
    // cost; the median says what a round usually was.
    let stage = |name: &str, run: &dyn Fn(&str)| {
        let mut times = vec![Vec::with_capacity(reps); queries.len()];
        for _ in 0..reps {
            for (text, times) in queries.iter().zip(&mut times) {
                let started = Instant::now();
                run(text);
                times.push(started.elapsed().as_secs_f64() * 1e6);
            }
        }
        times.iter_mut().for_each(|times| times.sort_by(f64::total_cmp));
        let mean = |at: usize| times.iter().map(|times| times[at]).sum::<f64>() / queries.len() as f64;
        println!("{name:<22}\t{:.1}\t{:.1}", mean(0), mean(reps / 2));
    };
    println!("{} keystrokes, {reps} rounds; mean microseconds per keystroke\nstage\tleast\tmedian", queries.len());
    stage("phase1", &|text| {
        std::hint::black_box(data.phase1(text));
    });
    let answers: HashMap<&str, (Phase1Response, Vec<FileEntry>)> =
        queries.iter().map(|text| (*text, (data.phase1(text), data.files(text)))).collect();
    let rows: HashMap<&str, (Phase1Rows, Vec<Rc<PaletteItem>>)> =
        answers.iter().map(|(text, (phase1, files))| (*text, (Phase1Rows::new(phase1.clone()), rows_of(files)))).collect();
    stage("rows of both replies", &|text| {
        let (phase1, files) = &answers[text];
        std::hint::black_box((Phase1Rows::new(phase1.clone()), rows_of(files)));
    });
    stage("sections before files", &|text| {
        std::hint::black_box(data.rebuild(text, &rows[text].0, None));
    });
    stage("sections with files", &|text| {
        std::hint::black_box(data.rebuild(text, &rows[text].0, Some(&rows[text].1)));
    });
    stage("files", &|text| {
        std::hint::black_box(data.files(text));
    });
}

fn main() {
    const USAGE: &str = "usage: search_audit <data folder> show|files|judge|bench ...";
    let args: Vec<String> = std::env::args().skip(1).collect();
    let data = load(args.first().expect(USAGE));
    match args.get(1).expect(USAGE).as_str() {
        "show" => args[2..].iter().for_each(|text| show(&data, text)),
        "files" => args[3..].iter().for_each(|text| list_files(&data, args[2].parse().expect("rows"), text)),
        "judge" => judge(&data, args.get(2).expect("cases.tsv"), args.get(3).cloned()),
        "bench" => bench(&data, args.get(2).map_or(21, |reps| reps.parse().expect("reps is a number"))),
        _ => panic!("{USAGE}"),
    }
}
