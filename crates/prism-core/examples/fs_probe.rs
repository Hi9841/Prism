//! Probe for the walk of the file index (`catalog::walk`).
//!
//! It only reads folders, but give it a test tree: a walk of a whole drive is work
//! that the user feels.
//!
//! ```text
//! fs_probe walk <root> [threads]     walk <root>, print the stats and the first 20 nodes
//! fs_probe build <root> [threads]    walk <root> into a store: the first build of an index
//! ```
//!
//! `index_probe` checks the whole index (walk, journal, snapshot) against the disk.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::Instant;

use prism_core::catalog::store::FsNode;
use prism_core::catalog::walk::{
    first_build_threads, root_record, walk_volume_options, walk_volume_to_sender,
    Exclusions, WalkOptions, WalkStats,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("walk") if args.len() >= 2 => walk(&args[1], args.get(2), args.get(3)),
        Some("build") if args.len() >= 2 => build_bench(&args[1], args.get(2)),
        _ => Err(
            "usage: fs_probe walk <root> [threads] [--fast] | build <root> [threads]"
                .to_string(),
        ),
    };
    match result {
        Ok(0) => {}
        Ok(code) => std::process::exit(code),
        Err(message) => {
            eprintln!("error: {message}");
            std::process::exit(1);
        }
    }
}

/// The exclusions the app uses by default, with the app data folder of Prism.
fn exclusions() -> Exclusions {
    Exclusions::default_list(&prism_core::host::data_dir())
}

fn walk(root: &str, threads: Option<&String>, flag: Option<&String>) -> Result<i32, String> {
    let exclusions = exclusions();
    let cancel = AtomicBool::new(false);
    let mut first = Vec::new();
    let mut excluded = 0u64;
    let mut sink = |node: FsNode| {
        if node.excluded {
            excluded += 1;
        }
        if first.len() < 20 {
            first.push(node);
        }
    };
    let fast = matches!(threads.map(String::as_str), Some("--fast"))
        || matches!(flag.map(String::as_str), Some("--fast"));
    let thread_count = match threads.map(String::as_str) {
        Some("--fast") => first_build_threads(),
        Some(text) => text.parse().map_err(|_| format!("bad thread count: {text}"))?,
        None => prism_core::catalog::walk::WALK_THREADS,
    };
    let stats = walk_volume_options(
        Path::new(root),
        &exclusions,
        &cancel,
        WalkOptions {
            threads: thread_count,
            background_throttle: !fast,
            synthetic: false,
        },
        &mut sink,
    )?;
    print_stats(&stats);
    println!("excluded folders: {excluded}");
    println!("first {} nodes:", first.len());
    for node in &first {
        print_node(node);
    }
    Ok(0)
}

/// Measures end-to-end cold first build (walk + single-channel SegmentBuilder::finish)
/// on a real directory or volume root without writing to `%APPDATA%`.
fn build_bench(root: &str, threads: Option<&String>) -> Result<i32, String> {
    use prism_core::catalog::store::{FileStore, VolumeBackend, VolumeMeta};
    let exclusions = exclusions();
    let cancel = AtomicBool::new(false);
    let thread_count = match threads {
        Some(text) => text.parse().map_err(|_| format!("bad thread count: {text}"))?,
        None => first_build_threads(),
    };
    let root_path = Path::new(root);
    let root_rec = root_record(root_path)?;
    let meta = VolumeMeta {
        volume_id: "bench".into(),
        mount_path: format!("{}\\", root.trim_end_matches(['\\', '/'])),
        root_record: root_rec,
        backend: VolumeBackend::Journal,
        journal_id: 0,
        next_usn: 0,
        exclusions: 0,
    };
    let store = FileStore::new();
    let total_started = Instant::now();
    let (slot, stats) = std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<Vec<FsNode>>(32);
        let options = WalkOptions {
            threads: thread_count,
            background_throttle: false,
            synthetic: false,
        };
        let walker = scope.spawn(move || {
            walk_volume_to_sender(root_path, &exclusions, &cancel, options, sender, None, &AtomicU64::new(0))
        });
        let slot = store.replace_volume_batched_checked(meta, receiver, || true);
        let stats = walker.join().expect("walker thread")?;
        Ok::<_, String>((slot, stats))
    })?;
    let total_ms = total_started.elapsed().as_millis();
    let live = slot.map_or(0, |s| store.live_count(s));
    print_stats(&stats);
    println!(
        "end-to-end build ({thread_count} threads, unthrottled): live={live}, walk={} ms, total={} ms, heap={:.1} MiB",
        stats.ms,
        total_ms,
        store.memory_bytes() as f64 / 1_048_576.0,
    );
    Ok(0)
}

fn print_stats(stats: &WalkStats) {
    let rate = (stats.entries * 1000).checked_div(stats.ms).unwrap_or(0);
    println!(
        "walk: entries={} folders={} denied={} ms={} ({} entries/s)",
        stats.entries, stats.folders, stats.denied, stats.ms, rate
    );
}

fn print_node(node: &FsNode) {
    println!(
        "  record={} seq={} parent={} {}{} {:?}",
        node.record,
        node.seq,
        node.parent_record,
        if node.is_dir { "dir" } else { "file" },
        if node.excluded { " EXCLUDED" } else { "" },
        node.name
    );
}
