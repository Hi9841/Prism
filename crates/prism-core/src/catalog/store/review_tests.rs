//! Tests of the review of the storage layer (2026-12-24).
//!
//! - `f<n>_`: finding number n. It fails until the finding is fixed.
//! - `ok_`: a check that found nothing.
//! - `m<n>_`: a measurement. Run it with `--ignored --nocapture`, in release.

use super::tests::*;
use super::*;

/// F1. `renew` replays only the changes that had an effect on the live store. A
/// folder that is hidden there still has its entries, so the walk of a folder
/// that comes back has no effect on them. The new base does not have them.
#[test]
fn f1_a_folder_that_comes_back_during_a_save_keeps_its_files() {
    let (store, slot) = store_with(sample());
    // `Docs` moves to a folder that is not in the index (the recycle bin).
    store.apply(slot, &[FsChange::Remove { record: 12, seq: 1 }]);
    // A full save or a merge starts.
    let frozen = store.freeze(|_| true).remove(0);
    let base = frozen.merged().expect("merged");
    // `Docs` comes back while the file is written: the feed walks it.
    store.apply(
        slot,
        &[upsert(dir(12, 11, "Docs")), upsert(file(20, 12, "report.txt")), upsert(file(22, 12, "budget.xlsx"))],
    );
    let live = all_paths(&store);
    assert!(live.contains(&"C:\\Users\\hi\\Docs\\budget.xlsx".to_string()));
    assert!(store.write().renew(&frozen, base).is_some());
    assert_eq!(all_paths(&store), live, "the save lost entries");
}

/// F1, the other form: a folder moves out of a hidden folder.
#[test]
fn f1_a_folder_that_leaves_a_hidden_folder_during_a_save_keeps_its_files() {
    let nodes = vec![dir(10, 5, "old"), dir(11, 10, "inner"), dir(12, 11, "deep"), file(20, 12, "report.txt")];
    let (store, slot) = store_with(nodes);
    store.apply(slot, &[FsChange::Remove { record: 10, seq: 1 }]);
    let frozen = store.freeze(|_| true).remove(0);
    let base = frozen.merged().expect("merged");
    store.apply(slot, &[upsert(dir(11, 5, "inner")), upsert(dir(12, 11, "deep")), upsert(file(20, 12, "report.txt"))]);
    let live = all_paths(&store);
    assert_eq!(live.len(), 3);
    assert!(store.write().renew(&frozen, base).is_some());
    assert_eq!(all_paths(&store), live, "the save lost entries");
}

/// F2. A merge that fails has thrown the unsaved changes away, but the files on
/// the disk still count as current: the next save writes the cursor only.
#[test]
fn f2_a_merge_that_fails_keeps_the_unsaved_changes() {
    let (temp, store, slot, path) = saved_store();
    // An empty name does not get into the store any more (F3), so a damaged file
    // makes the merge fail: in the spare bytes after the parents, which no read uses.
    let parents = store.read().segments().next().unwrap().base.parents.bytes.as_bytes().to_vec();
    drop(store);
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes.windows(parents.len()).position(|window| window == parents).expect("the parents");
    bytes[at + parents.len() - 1] ^= 0x80;
    std::fs::write(&path, &bytes).unwrap();
    let store = load_in(&temp);
    store.apply_and_checkpoint(slot, &[upsert(file(80, 12, "important.txt"))], 7, 500);
    assert!(store.compact().is_none(), "the merge fails");
    assert!(store.take_damaged() && !store.take_damaged(), "the app builds the index again");
    let live = exact(&store, "important.txt");
    let saved = store.save_in(&temp.0);
    let loaded = load_in(&temp);
    println!("save {saved:?}, cursor on disk {}", loaded.volumes()[0].next_usn);
    let behind = loaded.volumes()[0].next_usn < 500;
    assert!(behind || exact(&loaded, "important.txt") == live, "the cursor is ahead of the entries");
}

/// F3. One empty name makes every full save and every merge fail.
#[test]
fn f3_an_empty_name_does_not_stop_the_saves() {
    let (temp, store, slot, _) = saved_store();
    store.apply(slot, &[upsert(file(81, 12, ""))]);
    if let Err(error) = store.save_and_map_in(&temp.0) {
        panic!("no save any more: {error}");
    }
}

/// A chain of folders that is deeper than `MAX_DEPTH` (see `f4_`).
#[test]
fn ok_a_walk_keeps_a_deep_chain() {
    let depth = MAX_DEPTH as u64 + 900;
    let mut nodes: Vec<FsNode> = (0..depth).map(|n| dir(10 + n, if n == 0 { 5 } else { 9 + n }, "a")).collect();
    nodes.push(file(9_000, 10, "near-the-top.txt"));
    let (store, _) = store_with(nodes);
    let kept = store.live_count(0);
    println!("kept {kept} of {}", depth + 1);
    assert!(kept >= MAX_DEPTH as u64, "kept {kept}");
}

/// F5. A damaged base with no overlay is written again with a new checksum.
#[test]
fn f5_a_full_save_does_not_hide_damage() {
    let temp = TempDir::new();
    let (store, _) = store_with({
        let mut nodes = vec![dir(10, 5, "one"), dir(11, 5, "two")];
        nodes.extend((0..3_000u64).map(|n| file(100 + n, 10 + n % 2, &format!("file-{n}.txt"))));
        nodes
    });
    let (path, _) = store.save_and_map_in(&temp.0).expect("save");
    let good = all_paths(&store);
    let bytes = std::fs::read(&path).unwrap();
    let found = store.read().segments().next().unwrap().base.parents.bytes.as_bytes().to_vec();
    let parents = bytes.windows(found.len()).position(|window| window == found).expect("the parents");
    drop(store);
    let mut hidden = 0;
    for at in 0..40 {
        let mut bytes = bytes.clone();
        bytes[parents + 700 + at] ^= 1 << (at % 8);
        let bad = temp.0.join("file-index.9-9.bin");
        std::fs::write(&bad, &bytes).unwrap();
        assert!(FileStore::verify_snapshot(&bad).is_err());
        let store = FileStore::load_fast(&bad).expect("load");
        let other = TempDir::new();
        if let Ok((saved, _)) = store.save_and_map_in(&other.0) {
            let loaded = FileStore::load_fast(&saved).expect("load");
            hidden += usize::from(FileStore::verify_snapshot(&saved).is_ok() && all_paths(&loaded) != good);
        }
    }
    assert_eq!(hidden, 0, "of 40: wrong contents with a good checksum");
}

/// Volumes with nothing in them, and the largest values.
#[test]
fn ok_a_volume_with_no_entries_and_the_largest_numbers() {
    let temp = TempDir::new();
    let (store, slot) = store_with(vec![]);
    let largest = FsNode { seq: u16::MAX, ..file(MAX_RECORD - 1, 5, "last.txt") };
    let too_large =
        [file(MAX_RECORD, 5, "past.txt"), file(u64::from(u32::MAX) + 7, 5, "wide.txt"), file(u64::MAX, 5, "max.txt")];
    let other = store.replace_volume(meta("vol-d", "D:\\"), vec![largest.clone()]);
    store.save_in(&temp.0).expect("save");
    let loaded = load_in(&temp);
    assert_eq!((loaded.live_count(slot), loaded.live_count(other)), (0, 1));
    assert!(FileStore::verify_snapshot(&active_snapshot_path(&temp.0).unwrap()).is_ok());
    for change in too_large {
        assert!(!loaded.apply(slot, &[upsert(change)]), "it is ignored, not wrapped");
    }
    loaded.apply(slot, &[upsert(largest)]);
    loaded.save_in(&temp.0).expect("save");
    assert_eq!(all_paths(&load_in(&temp)), all_paths(&loaded));
    loaded.apply(other, &[FsChange::Remove { record: MAX_RECORD - 1, seq: u16::MAX }]);
    loaded.save_and_map_in(&temp.0).expect("save");
    assert_eq!((loaded.live_count(slot), loaded.live_count(other)), (1, 0));
    assert_eq!(all_paths(&load_in(&temp)), all_paths(&loaded));
}

/// Case folding that changes the length, in the base, the overlay and the log.
#[test]
fn ok_letters_whose_lowercase_has_another_length() {
    let temp = TempDir::new();
    let names = [
        "\u{130}STANBUL.txt", "i\u{307}stanbul.txt", "STRASSE", "Stra\u{df}e", "STRA\u{1e9e}E", "\u{212a}elvin.K",
        "kelvin.k", "Kelvin.K", "\u{212b}.\u{c5}", "\u{e5}.\u{e5}", "\u{2126}mega", "\u{3c9}mega", "\u{3f4}",
        "\u{3b8}", "\u{398}", "\u{1c5}", "\u{1c6}", "\u{1c4}", "\u{391}\u{3a3}", "\u{3b1}\u{3c2}", "\u{3b1}\u{3c3}",
        "\u{fb01}le", "FILE", "\u{23a}", "\u{2c65}", "\u{1f600}.PNG", "\u{fffd}", "\u{149}",
    ];
    let long = [254usize, 255, 256, 257, 510, 765];
    let long: Vec<String> = long.iter().flat_map(|&n| ["x".repeat(n), "X".repeat(n)]).collect();
    let mut nodes = vec![dir(10, 5, "d")];
    let all: Vec<String> = names.iter().map(|name| name.to_string()).chain(long).collect();
    let (first, second) = all.split_at(all.len() / 2);
    nodes.extend(first.iter().enumerate().map(|(n, name)| file(100 + n as u64, 10, name)));
    let (store, slot) = store_with(nodes);
    store.save_in(&temp.0).expect("save");
    let changes: Vec<FsChange> =
        second.iter().enumerate().map(|(n, name)| upsert(file(500 + n as u64, 10, name))).collect();
    store.apply(slot, &changes);
    let mut wanted: Vec<String> = all.iter().map(|name| format!("C:\\d\\{name}")).chain(["C:\\d".into()]).collect();
    wanted.sort();
    assert_eq!(all_paths(&store), wanted);
    store.save_in(&temp.0).expect("save");
    assert_eq!(all_paths(&load_in(&temp)), wanted);
    store.save_and_map_in(&temp.0).expect("save");
    assert_eq!(all_paths(&store), wanted);
    assert!(FileStore::verify_snapshot(&active_snapshot_path(&temp.0).unwrap()).is_ok());
    assert_places_match_paths(&load_in(&temp));
}

/// What the feed gives for a record that is now in the folder `parent`.
fn feed_of(store: &FileStore, slot: VolumeSlot, disk: &std::collections::BTreeMap<u64, FsNode>, record: u64) -> Vec<FsChange> {
    let node = &disk[&record];
    if !store.accepts_children(slot, node.parent_record) {
        return vec![FsChange::Remove { record, seq: 1 }];
    }
    let mut found = vec![node.clone()];
    if node.is_dir && !store.accepts_children(slot, record) {
        // The index does not look into it: a walk names everything in it.
        let mut at = 0;
        while at < found.len() {
            let folder = found[at].record;
            found.extend(disk.values().filter(|node| node.parent_record == folder).cloned());
            at += 1;
        }
    }
    found.into_iter().map(FsChange::Upsert).collect()
}

/// The random test again, with the case that the author's test leaves out: a
/// folder that is hidden comes back with a walk of its files. `in_window`: some
/// changes come between the start and the end of a merge.
fn random_moves(in_window: bool) -> Vec<String> {
    std::thread::scope(|scope| {
        let part = |first: u64| scope.spawn(move || random_moves_of(first..first + 10, in_window));
        let parts = [part(0), part(10), part(20), part(30)];
        parts.into_iter().flat_map(|part| part.join().expect("a part")).collect()
    })
}

fn random_moves_of(seeds: std::ops::Range<u64>, in_window: bool) -> Vec<String> {
    let mut wrong = Vec::new();
    for seed in seeds {
        let mut random = Random(seed * 131 + 9);
        let temp = TempDir::new();
        let mut nodes: Vec<FsNode> =
            (10..40).map(|r| dir(r, if r < 14 { 5 } else { 10 + r % 4 }, &format!("Dir{}", r % 9))).collect();
        nodes.push(excluded(9, 5, "node_modules"));
        nodes.extend((100..300).map(|r| file(r, 10 + r % 30, &format!("F{}", r % 60))));
        // Parent 0 is outside of the index.
        let mut disk: std::collections::BTreeMap<u64, FsNode> =
            nodes.iter().map(|node| (node.record, node.clone())).collect();
        let (plain, slot) = store_with(nodes.clone());
        let (mut moving, _) = store_with(nodes);
        let mut window: Option<(Segment, Arc<Base>)> = None;
        'steps: for step in 0..200i64 {
            let is_dir = random.below(2) == 0;
            let record = if is_dir { 10 + random.below(30) } else { 100 + random.below(200) };
            let parent = [0, 0, 5, 10, 11, 12, 13][random.below(7) as usize];
            // Not below itself.
            let mut above = parent;
            for _ in 0..50 {
                if above == record {
                    continue 'steps;
                }
                above = disk.get(&above).map_or(5, |node| node.parent_record);
            }
            disk.get_mut(&record).unwrap().parent_record = parent;
            for store in [&plain, &moving] {
                let changes = feed_of(store, slot, &disk, record);
                store.apply_and_checkpoint(slot, &changes, 7, step);
            }
            match random.below(12) {
                0 if in_window && window.is_none() => {
                    let frozen = moving.freeze(|_| true).remove(0);
                    let base = frozen.merged().expect("merged");
                    moving.write().on_disk = None;
                    window = Some((frozen, base));
                }
                1 | 2 if window.is_some() => {
                    let (frozen, base) = window.take().unwrap();
                    moving.write().renew(&frozen, base).expect("renewed");
                }
                3 if window.is_none() => drop(moving.compact()),
                4..7 if window.is_none() => drop(moving.save_in(&temp.0).expect("save")),
                7 if window.is_none() => {
                    moving.save_in(&temp.0).expect("save");
                    moving = load_in(&temp);
                }
                _ => {}
            }
            if window.is_none() && all_paths(&moving) != all_paths(&plain) {
                let (right, held) = (all_paths(&plain).len(), all_paths(&moving).len());
                wrong.push(format!("seed {seed} step {step}: {held} entries instead of {right}"));
                break;
            }
        }
    }
    wrong
}

#[test]
fn ok_random_moves_with_saves_between_them() {
    assert_eq!(random_moves(false), Vec::<String>::new());
}

#[test]
fn f1_random_moves_during_saves() {
    let wrong = random_moves(true);
    assert!(wrong.is_empty(), "{} of 40 runs: {wrong:#?}", wrong.len());
}

/// Private memory of an overlay.
#[test]
#[ignore = "a measurement"]
fn m1_private_memory_of_an_overlay() {
    let (_temp, store, slot, _) = saved_store();
    let mut n = 0u64;
    for wanted in [MAX_OVERLAY, 2 * MAX_OVERLAY, 3 * MAX_OVERLAY, MAX_OVERLAY_WITHOUT_SAVE] {
        while store.overlay_len() < wanted {
            let count = 4_000.min((wanted - store.overlay_len()) as u64);
            let new = |n: u64| FsNode { seq: (n / 50_000) as u16, ..file(1_000 + n % 50_000, 12, &format!("tmp{n:08x}.tmp")) };
            store.apply(slot, &(n..n + count).map(|n| upsert(new(n))).collect::<Vec<_>>());
            n += count;
        }
        println!("overlay {} -> {} KiB private", store.overlay_len(), store.memory_bytes() / 1024);
    }
}

/// F1 with a real save on another thread.
#[test]
fn f1_a_real_save_loses_the_files_of_a_folder_that_comes_back() {
    let temp = TempDir::new();
    let (store, slot) = store_with({
        let mut nodes = sample();
        nodes.push(dir(13, 5, "bulk"));
        nodes.extend((0..60_000u64).map(|n| file(1_000 + n, 13, &format!("bulk-{n:x}.dat"))));
        nodes
    });
    store.save_in(&temp.0).expect("save");
    store.apply_and_checkpoint(slot, &[FsChange::Remove { record: 12, seq: 1 }], 7, 200);
    std::thread::scope(|scope| {
        let save = scope.spawn(|| store.save_and_map_in(&temp.0).expect("a full save"));
        while store.read().on_disk.is_some() {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(!save.is_finished(), "the save still runs");
        let walk =
            [upsert(dir(12, 11, "Docs")), upsert(file(20, 12, "report.txt")), upsert(file(22, 12, "budget.xlsx"))];
        store.apply_and_checkpoint(slot, &walk, 7, 300);
        assert_eq!(exact(&store, "budget.xlsx").len(), 1, "it is there during the save");
        save.join().expect("the save");
    });
    println!("after the save: {} in the store", exact(&store, "budget.xlsx").len());
    store.save_in(&temp.0).expect("save");
    let loaded = load_in(&temp);
    println!("after a restart: {}, cursor {}", exact(&loaded, "budget.xlsx").len(), loaded.volumes()[0].next_usn);
    assert_eq!(exact(&loaded, "budget.xlsx").len(), 1, "lost for good: the cursor is past the change");
}

/// F4, after a merge: the entries are in the order of their names, so the
/// deepest folder can come first.
#[test]
fn f4_a_merge_keeps_a_deep_chain() {
    let depth = MAX_DEPTH as u64 + 900;
    let name = |n: u64| if n + 1 == depth { "a" } else { "bb" };
    let mut nodes: Vec<FsNode> =
        (0..depth).map(|n| dir(10 + n, if n == 0 { 5 } else { 9 + n }, name(n))).collect();
    nodes.push(file(9_000, 10, "near-the-top.txt"));
    let (store, slot) = store_with(nodes);
    let before = store.live_count(0);
    for step in 0..2 {
        store.apply(slot, &[upsert(file(9_001 + step, 5, "new.txt"))]);
        store.compact().expect("a merge");
        println!("{before} entries, {} after merge {step}", store.live_count(0));
    }
    assert!(store.live_count(0) >= MAX_DEPTH as u64);
}

/// How often the replace of the pointer fails on a PC with a virus scanner.
#[test]
#[ignore = "a measurement"]
fn m2_full_saves_that_fail() {
    let results: Vec<(usize, Vec<String>)> = std::thread::scope(|scope| {
        let part = || {
            scope.spawn(|| {
                let (temp, store, slot, _) = saved_store();
                let mut errors = Vec::new();
                let started = Instant::now();
                let mut saves = 0;
                while started.elapsed() < Duration::from_secs(20) {
                    store.apply(slot, &[upsert(file(1_000 + saves as u64, 12, "x.txt"))]);
                    saves += 1;
                    if let Err(error) = store.save_and_map_in(&temp.0) {
                        errors.push(error);
                    }
                }
                (saves, errors)
            })
        };
        let parts = [part(), part()];
        parts.into_iter().map(|part| part.join().expect("a part")).collect()
    });
    let saves: usize = results.iter().map(|part| part.0).sum();
    let mut errors: Vec<&String> = results.iter().flat_map(|part| &part.1).collect();
    println!("{} of {saves} full saves failed", errors.len());
    errors.dedup();
    println!("{errors:?}");
}

/// Digests of what a file holds, to compare with another reader of format v6
/// (the digests are sums of crc32, so another program can make them too). Prints
/// numbers only. `PRISM_REVIEW_INDEX` is the file.
#[test]
#[ignore = "a measurement"]
fn m3_digest_of_a_converted_index() {
    let Ok(path) = std::env::var("PRISM_REVIEW_INDEX") else { return };
    let digest = |store: &FileStore, what: &str| {
        let inner = store.read();
        for segment in inner.segments() {
            let (mut entries, mut paths, mut records) = (0u64, 0u64, 0u64);
            let mut held = vec![NONE; segment.entries()];
            for (record, entry) in Source::records(segment) {
                held[entry as usize] = record;
            }
            let mut reader = segment.paths();
            for (entry, &record) in held.iter().enumerate().skip(1) {
                let flags = segment.flags_of(entry);
                if flags & FLAG_DEAD != 0 || !segment.parent_alive(entry) {
                    continue;
                }
                let kind = (flags & (FLAG_DIRECTORY | FLAG_EXCLUDED)) >> 13;
                let text = format!("{}|{kind}", reader.path(entry as u32));
                entries += 1;
                paths = paths.wrapping_add(u64::from(crc32fast::hash(text.as_bytes())));
                let text = format!("{record}|{}|{text}", segment.seq_of(entry));
                records = records.wrapping_add(u64::from(crc32fast::hash(text.as_bytes())));
            }
            println!("DIGEST {} {entries} {paths} {records} {what}", segment.slot);
        }
    };
    let started = Instant::now();
    let store = FileStore::load_fast(std::path::Path::new(&path)).expect("load");
    println!("load in {} ms", started.elapsed().as_millis());
    digest(&store, "converted");
    let temp = TempDir::new();
    let (saved, bytes) = store.save_and_map_in(&temp.0).expect("save");
    digest(&store, "saved");
    let started = Instant::now();
    println!("{bytes} bytes, check {:?} in {} ms", FileStore::verify_snapshot(&saved), started.elapsed().as_millis());
    digest(&load_in(&temp), "loaded");
    let slot = store.volumes().first().and_then(|meta| store.volume_slot(&meta.volume_id)).unwrap();
    let root = store.volumes()[0].root_record;
    store.apply(slot, &[upsert(file(MAX_RECORD - 5, root, "x.txt"))]);
    let started = Instant::now();
    let base = store.freeze(|_| true).remove(0).merged().expect("merged");
    println!("a merge takes {} ms", started.elapsed().as_millis());
    drop(base);
    store.save_and_map_in(&temp.0).expect("save");
    println!("a merge and a full save take {} ms", started.elapsed().as_millis());
    store.apply(slot, &[FsChange::Remove { record: MAX_RECORD - 5, seq: 1 }]);
    store.save_and_map_in(&temp.0).expect("save");
    digest(&store, "merged twice");
}

// --- Stops at random moments. Change number `k` of a volume depends on `k`
// only, and the cursor is `k`. So the cursor on the disk tells what has to be there.

fn kill_nodes() -> Vec<FsNode> {
    let mut nodes: Vec<FsNode> = (10..40).map(|r| dir(r, if r < 14 { 5 } else { 10 + r % 4 }, &format!("Dir{}", r % 9))).collect();
    nodes.extend((100..900).map(|r| file(r, 10 + r % 30, &format!("File-{}.txt", r % 300))));
    nodes
}

fn kill_change(volume: u64, k: u64) -> FsChange {
    let mut random = Random(volume << 40 ^ k.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    random.below(9);
    match random.below(8) {
        // A folder below 14 stays, and the others move among those: none is hidden.
        0 => {
            let record = 14 + random.below(26);
            upsert(dir(record, 10 + random.below(4), &format!("Moved{}", random.below(5))))
        }
        1 | 2 => FsChange::Remove { record: 100 + random.below(1_500), seq: 1 },
        _ => {
            let name = format!("{}-{}.TXT", ["New", "new", "Été", "0123456789abcdef"][random.below(4) as usize], random.below(400));
            upsert(file(100 + random.below(1_500), 10 + random.below(30), &name))
        }
    }
}

const KILL_VOLUMES: [&str; 2] = ["vol-c", "vol-d"];

/// The process that is killed: writers, a walk, a merge, searches and saves.
#[test]
fn child_of_the_kill_test() {
    let Ok(dir) = std::env::var("PRISM_REVIEW_CHILD") else { return };
    let dir = std::path::PathBuf::from(dir);
    let mostly_logs = std::env::var("PRISM_REVIEW_LOGS").is_ok();
    let store = FileStore::load_fast_in(&dir).map_or_else(|_| FileStore::new(), |loaded| loaded.0);
    if store.volumes().is_empty() {
        for volume in KILL_VOLUMES {
            store.replace_volume(VolumeMeta { next_usn: 0, ..meta(volume, "C:\\") }, kill_nodes());
        }
        store.save_in(&dir).expect("the first save");
    }
    std::thread::scope(|scope| {
        for (volume, id) in KILL_VOLUMES.into_iter().enumerate() {
            let store = &store;
            scope.spawn(move || {
                let slot = store.volume_slot(id).unwrap();
                let mut k = store.volumes().iter().find(|meta| meta.volume_id == id).unwrap().next_usn as u64;
                loop {
                    let batch: Vec<FsChange> = (k + 1..=k + 1 + k % 20).map(|k| kill_change(volume as u64, k)).collect();
                    k += batch.len() as u64;
                    store.apply_and_checkpoint(slot, &batch, 7, k as i64);
                    std::thread::sleep(Duration::from_micros(k % 700));
                }
            });
        }
        scope.spawn(|| {
            // A volume that is walked again: as many files as its cursor says.
            for n in 1u64.. {
                if mostly_logs {
                    return;
                }
                let files = (0..n % 50).map(|r| file(100 + r, 5, &format!("w{r}"))).collect::<Vec<_>>();
                store.replace_volume(VolumeMeta { next_usn: (n % 50) as i64, ..meta("vol-e", "E:\\") }, files);
                std::thread::sleep(Duration::from_millis(3 + n % 40));
                if n % 7 == 0 {
                    store.remove_volume("vol-e");
                }
            }
        });
        scope.spawn(|| loop {
            find(&store, "new");
            std::thread::sleep(Duration::from_millis(1));
        });
        for n in 0..u64::MAX {
            match n % 6 {
                0 | 1 if mostly_logs && n % 60 != 1 => drop(store.save_in(&dir)),
                0 => drop(store.save_and_map_in(&dir)),
                1 => drop(store.compact()),
                _ => drop(store.save_in(&dir)),
            }
            std::thread::sleep(Duration::from_millis(n % 9));
        }
    });
}

#[test]
fn ok_a_killed_process_leaves_a_cursor_that_fits_the_entries() {
    let temp = TempDir::new();
    let mut models: Vec<(u64, FileStore, VolumeSlot)> = (0..2)
        .map(|_| store_with(kill_nodes()))
        .map(|(store, slot)| (0, store, slot))
        .collect();
    let started = Instant::now();
    let (mut kills, mut logs, mut steps) = (0u64, 0, 0);
    let mut left = 0;
    // `PRISM_REVIEW_SECONDS` makes it longer. 45 s gave 167 kills in release.
    let seconds = std::env::var("PRISM_REVIEW_SECONDS").ok().and_then(|text| text.parse().ok()).unwrap_or(10);
    while started.elapsed() < Duration::from_secs(seconds) {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        if kills % 4 != 0 {
            command.env("PRISM_REVIEW_LOGS", "1");
        }
        let mut child = command
            .args(["child_of_the_kill_test"])
            .env("PRISM_REVIEW_CHILD", &temp.0)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("the child");
        std::thread::sleep(Duration::from_millis(60 + kills * 37 % 400));
        assert!(child.try_wait().unwrap().is_none(), "the child ended by itself");
        child.kill().expect("kill");
        child.wait().expect("wait");
        kills += 1;
        let Ok((store, path)) = FileStore::load_fast_in(&temp.0) else {
            assert!(steps == 0, "nothing to load after kill {kills}");
            continue;
        };
        FileStore::verify_snapshot(&path).expect("a good snapshot");
        logs += usize::from(log_exists(&path));
        for meta in store.volumes() {
            let slot = store.volume_slot(&meta.volume_id).unwrap();
            let Some(volume) = KILL_VOLUMES.iter().position(|id| *id == meta.volume_id) else {
                assert_eq!(store.live_count(slot), meta.next_usn as u64, "the walked volume after kill {kills}");
                continue;
            };
            let (at, model, model_slot) = &mut models[volume];
            assert!(meta.next_usn as u64 >= *at, "the cursor went back after kill {kills}");
            while *at < meta.next_usn as u64 {
                *at += 1;
                steps += 1;
                model.apply(*model_slot, &[kill_change(volume as u64, *at)]);
            }
            let held = |store: &FileStore, slot: VolumeSlot| {
                let inner = store.read();
                let segment = inner.segment(slot).unwrap();
                let live = |entry: &usize| segment.flags_of(*entry) & FLAG_DEAD == 0 && segment.parent_alive(*entry);
                sorted((1..segment.entries()).filter(live).map(|entry| segment.path_of(entry as u32)).collect())
            };
            assert!(held(&store, slot) == held(model, *model_slot), "volume {volume} at {at} after kill {kills}");
        }
        let files = std::fs::read_dir(&temp.0).unwrap().flatten().map(|file| file.file_name().into_string().unwrap());
        let (temporary, index): (Vec<String>, Vec<String>) = files.partition(|name| name.ends_with(".tmp"));
        assert!(index.len() <= 3, "{index:?} after kill {kills}");
        left = temporary.len();
    }
    println!("{left} old .tmp files stay for ever");
    println!("{kills} kills, {logs} with a log, {steps} changes");
}

fn log_exists(snapshot: &std::path::Path) -> bool {
    snapshot.with_extension("log").exists()
}
