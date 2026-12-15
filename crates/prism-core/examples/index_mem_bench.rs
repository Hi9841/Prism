//! Offline memory and search bench of the file store: loads a snapshot copy
//! (no walk, no journal, no disk checks) and runs a fixed query set.
//!
//! `index_mem_bench <file-index.bin> <results.txt> [reps]`
//! `index_mem_bench --generate <entries> <file-index.bin>`
//!
//! Prints the store's own buffer total (`memory_bytes`), the process private
//! bytes and working set after the load, and the median candidate time per
//! query over `reps` rounds. Writes the ranked candidates of each query to
//! `results.txt`, so two builds can be compared line by line.

use std::io::Write;
use std::path::Path;
use std::time::Instant;

use prism_core::catalog::store::{FileStore, FsNode, NameQuery, VolumeBackend, VolumeMeta};

/// Typical names, names with many copies (tie breaks), short and long queries,
/// several tokens, and typos.
const QUERIES: &[&str] = &[
    "readme", "readme.md", "index.js", "package.json", "license", "main", "setup", "config", "png",
    "ui", "lib", "test", "chrome", "notepad", "desktop", "prism", "cargo", "node", "dll", "exe",
    "photo", "invoice", "2026", "report pdf", "src main", "settings json", "mod.rs", "cargo.toml",
    "app", "icon", "fle-0042", "progam files", "documnets", "screenshot", "download", "music",
    "video", "zip", "log", "temp",
];

#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_usage: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> isize;
    fn K32GetProcessMemoryInfo(process: isize, counters: *mut ProcessMemoryCounters, size: u32) -> i32;
}

/// (private bytes, working set) of this process, in MiB.
fn process_memory() -> (f64, f64) {
    let mut counters = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        ..Default::default()
    };
    // SAFETY: a valid out pointer with its size in `cb`.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    assert!(ok != 0, "GetProcessMemoryInfo failed");
    let mib = |bytes: usize| bytes as f64 / 1_048_576.0;
    (mib(counters.private_usage), mib(counters.working_set_size))
}

/// Generates a realistic synthetic NTFS snapshot with sparse MFT record ids,
/// realistic unique-name ratio (~35%, matching a 2.64M-entry Windows drive's
/// ~937k unique names), and realistic filenames covering `QUERIES` (leaving
/// only the three typo queries to exercise the typo pass).
fn generate_synthetic(entries: usize, out_path: &Path) {
    const COMMON_NAMES: &[&str] = &[
        "README.md", "index.js", "package.json", "LICENSE", "main.rs", "setup.exe",
        "config.toml", "icon.png", "lib.rs", "test.rs", "settings.json", "mod.rs",
        "Cargo.toml", "report.pdf", "invoice-2026.pdf", "screenshot.png", "notes.txt",
        "app.dll", "photo.png", "clip.mp4", "track.mp3", "archive.zip", "debug.log",
        "chrome.exe", "notepad.exe", "prism.exe", "cargo.exe", "node.exe", "ui.tsx",
        "video.mp4", "music.flac", "download.zip", "temp.log", "src-main.rs", "report-pdf.txt",
    ];
    const TOP_DIRS: &[&str] = &[
        "Users", "Program Files", "Program Files (x86)", "Projects", "Media", "Documents", "Desktop", "Downloads",
    ];
    const SUB_DIRS: &[&str] = &[
        "src", "assets", "docs", "tests", "components", "downloads", "pictures", "music", "videos", "temp",
    ];
    const EXTS: &[&str] = &["rs", "ts", "js", "json", "md", "png", "pdf", "txt", "exe", "dll", "zip", "log"];

    let started = Instant::now();
    let store = FileStore::new();
    let root_record: u64 = 5;
    let folder_count = (entries / 16).clamp(16, 120_000);
    // Keep unique names around ~35% of entries (e.g. ~924k for 2.64M entries),
    // matching the measured real-drive duplication ratio in oploop/LEDGER.md.
    let unique_pool = (entries / 3).max(1_000);
    let mut nodes = Vec::with_capacity(entries);

    // Build folder hierarchy with sparse NTFS-like record numbers (stride 3).
    let mut record = 100u64;
    let mut dir_records = Vec::with_capacity(folder_count);
    for i in 0..folder_count {
        let parent_record = if i < TOP_DIRS.len() {
            root_record
        } else {
            dir_records[(i - TOP_DIRS.len()) % i.min(4096)]
        };
        let name = if i < TOP_DIRS.len() {
            TOP_DIRS[i].to_owned()
        } else if i < TOP_DIRS.len() + SUB_DIRS.len() * 8 {
            format!("{}-{}", SUB_DIRS[i % SUB_DIRS.len()], i)
        } else {
            format!("dir-{:06}", i % (folder_count / 2).max(1))
        };
        nodes.push(FsNode {
            record,
            seq: 1,
            parent_record,
            name,
            is_dir: true,
            excluded: false,
            link: false,
        });
        dir_records.push(record);
        record += 3;
    }

    let file_count = entries.saturating_sub(folder_count);
    for i in 0..file_count {
        let parent_record = dir_records[i % dir_records.len()];
        let name = if i < COMMON_NAMES.len() * 64 {
            COMMON_NAMES[i % COMMON_NAMES.len()].to_owned()
        } else if i % 5 == 0 {
            format!("file-{:04}.{}", i % 2000, EXTS[i % EXTS.len()])
        } else {
            format!("item-{:07}.{}", i % unique_pool, EXTS[i % EXTS.len()])
        };
        nodes.push(FsNode {
            record,
            seq: 1,
            parent_record,
            name,
            is_dir: false,
            excluded: false,
            link: false,
        });
        record += 3;
    }

    let build_started = Instant::now();
    store.replace_volume(
        VolumeMeta {
            volume_id: "synthetic-c".into(),
            mount_path: "C:\\".into(),
            root_record,
            backend: VolumeBackend::Journal,
            journal_id: 1,
            next_usn: 100,
            exclusions: 0,
        },
        nodes,
    );
    let build_ms = build_started.elapsed().as_secs_f64() * 1000.0;
    let heap_before_save = store.memory_bytes() as f64 / 1_048_576.0;
    let save_started = Instant::now();
    let bytes = store.save_and_map(out_path).expect("save synthetic snapshot");
    let save_ms = save_started.elapsed().as_secs_f64() * 1000.0;
    let total_ms = started.elapsed().as_secs_f64() * 1000.0;
    println!(
        "generated {entries} entries (max record {record}): build {build_ms:.0} ms (heap {heap_before_save:.1} MiB), save_and_map {save_ms:.0} ms, total {total_ms:.0} ms"
    );
    println!(
        "snapshot {:.1} MiB ({:.1} B/entry); after save_and_map: store heap {:.2} MiB, mapped {:.1} MiB",
        bytes as f64 / 1_048_576.0,
        bytes as f64 / entries.max(1) as f64,
        store.memory_bytes() as f64 / 1_048_576.0,
        store.mapped_bytes() as f64 / 1_048_576.0,
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let first = args.next().expect("usage: index_mem_bench <file-index.bin> <results.txt> [reps]");
    if first == "--generate" {
        let count: usize = args.next().expect("missing entry count").parse().expect("count is a number");
        let out = args.next().expect("missing output snapshot path");
        generate_synthetic(count, Path::new(&out));
        return;
    }
    let snapshot = first;
    let results = args.next().expect("usage: index_mem_bench <file-index.bin> <results.txt> [reps]");
    let reps: usize = args.next().map_or(5, |r| r.parse().expect("reps is a number"));

    let (private_before, ws_before) = process_memory();
    let fast_started = Instant::now();
    let fast_store = FileStore::load_fast(Path::new(&snapshot)).expect("load_fast snapshot");
    let fast_load_ms = fast_started.elapsed().as_secs_f64() * 1000.0;
    let (private_fast, ws_fast) = process_memory();
    println!(
        "load_fast {fast_load_ms:.2} ms  (private +{:.2} MiB, working set +{:.2} MiB)",
        private_fast - private_before,
        ws_fast - ws_before
    );
    let verify_started = Instant::now();
    FileStore::verify_snapshot(Path::new(&snapshot)).expect("verify_snapshot");
    let verify_ms = verify_started.elapsed().as_secs_f64() * 1000.0;
    let (private_post_verify, ws_post_verify) = process_memory();
    println!(
        "verify_snapshot {verify_ms:.1} ms  (post-verify private +{:.2} MiB, working set +{:.2} MiB)",
        private_post_verify - private_before,
        ws_post_verify - ws_before
    );
    drop(fast_store);

    let (private_before, ws_before) = process_memory();
    let started = Instant::now();
    let store = FileStore::load(Path::new(&snapshot)).expect("load snapshot");
    let load_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (private_after, ws_after) = process_memory();
    println!("load (verified) {load_ms:.1} ms");
    println!(
        "store heap {:.1} MiB, mapped {:.1} MiB",
        store.memory_bytes() as f64 / 1_048_576.0,
        store.mapped_bytes() as f64 / 1_048_576.0
    );
    println!(
        "process private {:.1} MiB (+{:.1}), working set {:.1} MiB (+{:.1})",
        private_after,
        private_after - private_before,
        ws_after,
        ws_after - ws_before
    );

    if std::env::var_os("INDEX_BENCH_COMPACT").is_some() {
        let started = Instant::now();
        match store.compact() {
            Some(done) => println!(
                "compact: dropped {} kept {} in {:.0} ms; store buffers {:.1} MiB, process private {:.1} MiB",
                done.dropped,
                done.kept,
                started.elapsed().as_secs_f64() * 1000.0,
                store.memory_bytes() as f64 / 1_048_576.0,
                process_memory().0
            ),
            None => println!("compact: nothing to do"),
        }
    }

    let never = || false;
    let mut out = std::fs::File::create(&results).expect("create results file");
    let mut medians = Vec::new();
    for query in QUERIES {
        let lower = query.to_lowercase();
        let tokens: Vec<&str> = lower.split_whitespace().collect();
        let parsed = NameQuery::new(&lower, &tokens);
        let mut times = Vec::with_capacity(reps);
        let mut last = None;
        for _ in 0..reps {
            let started = Instant::now();
            let found = store.candidates(&parsed, 8, true, &never);
            times.push(started.elapsed().as_secs_f64() * 1000.0);
            last = Some(found);
        }
        times.sort_by(f64::total_cmp);
        let median = times[times.len() / 2];
        medians.push(median);
        let found = last.expect("at least one rep");
        if std::env::var_os("INDEX_BENCH_VERBOSE").is_some() {
            println!("  {query:<16} {median:6.2} ms  hits={} typos={}", found.entries.len(), found.typos.len());
        }
        writeln!(out, "## {query}").unwrap();
        for entry in &found.entries {
            writeln!(out, "{}", entry.display_path).unwrap();
        }
        for (entry, rank) in &found.typos {
            writeln!(out, "~{rank} {}", entry.display_path).unwrap();
        }
    }
    let total: f64 = medians.iter().sum();
    println!("queries {} median sum {total:.1} ms", QUERIES.len());
}
