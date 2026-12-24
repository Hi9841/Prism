use super::search::Hit;
use super::*;
use crate::catalog::search::{name_score, path_depth, path_penalty};
use std::path::{Path, PathBuf};

pub(super) fn meta(volume_id: &str, mount: &str) -> VolumeMeta {
    VolumeMeta {
        volume_id: volume_id.into(),
        mount_path: mount.into(),
        root_record: 5,
        backend: VolumeBackend::Journal,
        journal_id: 7,
        next_usn: 100,
        exclusions: 0,
    }
}

pub(super) fn node(record: u64, parent: u64, name: &str, is_dir: bool) -> FsNode {
    FsNode {
        record,
        seq: 1,
        parent_record: parent,
        name: name.into(),
        is_dir,
        excluded: false,
        link: false,
    }
}

pub(super) fn dir(record: u64, parent: u64, name: &str) -> FsNode {
    node(record, parent, name, true)
}

pub(super) fn file(record: u64, parent: u64, name: &str) -> FsNode {
    node(record, parent, name, false)
}

pub(super) fn excluded(record: u64, parent: u64, name: &str) -> FsNode {
    FsNode { excluded: true, ..dir(record, parent, name) }
}

pub(super) fn upsert(node: FsNode) -> FsChange {
    FsChange::Upsert(node)
}

/// `C:\Users\hi\Docs\report.txt`, `C:\Users\hi\Report-2.TXT`, and more.
pub(super) fn sample() -> Vec<FsNode> {
    vec![
        dir(10, 5, "Users"),
        dir(11, 10, "hi"),
        dir(12, 11, "Docs"),
        file(20, 12, "report.txt"),
        file(21, 11, "Report-2.TXT"),
        file(22, 12, "budget.xlsx"),
    ]
}

pub(super) fn store_with(nodes: Vec<FsNode>) -> (FileStore, VolumeSlot) {
    let store = FileStore::new();
    let slot = store.replace_volume(meta("vol-c", "C:\\"), nodes);
    (store, slot)
}

/// The display paths a query finds, in rank order.
pub(super) fn find(store: &FileStore, text: &str) -> Vec<String> {
    let tokens = text.split_whitespace().collect::<Vec<_>>();
    let query = NameQuery::new(text, &tokens);
    store
        .candidates(&query, 500, false, &|| false)
        .entries
        .into_iter()
        .map(|entry| entry.display_path)
        .collect()
}

/// The files whose name is `name` (a query also finds weaker matches).
pub(super) fn exact(store: &FileStore, name: &str) -> Vec<String> {
    find(store, name)
        .into_iter()
        .filter(|path| path.to_lowercase().ends_with(&format!("\\{}", name.to_lowercase())))
        .collect()
}

pub(super) fn sorted(mut paths: Vec<String>) -> Vec<String> {
    paths.sort();
    paths
}

fn entries(store: &FileStore, slot: VolumeSlot) -> usize {
    store.read().segment(slot).unwrap().entries()
}

/// Every entry's penalty and places equal what `path_penalty`, `path_depth` and
/// the length of its display path give. The places come from the parent chain.
pub(super) fn assert_places_match_paths(store: &FileStore) {
    let inner = store.read();
    for segment in inner.segments() {
        for entry in 1..segment.entries() {
            let flags = segment.flags_of(entry);
            if flags & FLAG_DEAD != 0 || !segment.parent_alive(entry) {
                continue;
            }
            let path = segment.path_of(entry as u32);
            let mut names = segment.names();
            let lower = names.text(segment.name_of(entry) as usize);
            let penalty = i32::from(flags & FLAG_PENALTY_MASK) * PENALTY_STEP;
            assert_eq!(penalty, path_penalty(&path, lower), "penalty of {path}");
            let places = (path_depth(&path).min(0xffff) as u32) << 16 | path.len().min(0xffff) as u32;
            assert_eq!(segment.places_of(entry as u32), places, "places of {path}");
        }
    }
}

/// A folder of its own under `target/tmp`.
pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("tmp")
            .join(format!(
                "store-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            ));
        std::fs::create_dir_all(&dir).expect("create the test folder");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn builds_paths_from_the_parent_chain() {
    let (store, slot) = store_with(sample());
    assert_eq!(store.live_count(slot), 6);
    assert_eq!(
        sorted(find(&store, "report")),
        vec!["C:\\Users\\hi\\Docs\\report.txt", "C:\\Users\\hi\\Report-2.TXT"]
    );
    // A child of the volume root has the form `C:\name`.
    let (store, _) = store_with(vec![file(30, 5, "top.txt")]);
    assert_eq!(find(&store, "top"), vec!["C:\\top.txt"]);
    // A mount point below a folder.
    let store = FileStore::new();
    store.replace_volume(meta("vol-m", "D:\\Mount\\"), vec![file(30, 5, "a.txt")]);
    assert_eq!(find(&store, "a.txt"), vec!["D:\\Mount\\a.txt"]);
    assert_places_match_paths(&store);
}

#[test]
fn candidates_carry_name_and_kind() {
    let (store, _) = store_with(sample());
    let tokens = ["report"];
    let query = NameQuery::new("report", &tokens);
    let found = store.candidates(&query, 10, false, &|| false);
    let entry = found
        .entries
        .iter()
        .find(|entry| entry.lower_name == "report-2.txt")
        .unwrap();
    assert!(!entry.is_directory);
    assert_eq!(entry.display_path, "C:\\Users\\hi\\Report-2.TXT");
    let tokens = ["docs"];
    let query = NameQuery::new("docs", &tokens);
    let found = store.candidates(&query, 10, false, &|| false);
    assert_eq!(found.entries.len(), 1);
    assert!(found.entries[0].is_directory);
}

#[test]
fn insert_rename_move_and_remove() {
    let (store, slot) = store_with(sample());
    let before = entries(&store, slot);

    // A new file.
    store.apply(slot, &[upsert(file(23, 12, "new-file.md"))]);
    assert_eq!(find(&store, "new-file"), vec!["C:\\Users\\hi\\Docs\\new-file.md"]);
    assert_eq!(entries(&store, slot), before + 1);

    // A rename in place: the same entry, another name.
    store.apply(slot, &[upsert(file(23, 12, "Renamed.MD"))]);
    assert!(find(&store, "new-file").is_empty());
    assert_eq!(find(&store, "renamed"), vec!["C:\\Users\\hi\\Docs\\Renamed.MD"]);
    assert_eq!(entries(&store, slot), before + 1);

    // A move in place.
    store.apply(slot, &[upsert(file(23, 11, "Renamed.MD"))]);
    assert_eq!(find(&store, "renamed"), vec!["C:\\Users\\hi\\Renamed.MD"]);
    assert_eq!(entries(&store, slot), before + 1);

    // A case-only rename keeps the lowercase name.
    store.apply(slot, &[upsert(file(23, 11, "renamed.md"))]);
    assert_eq!(find(&store, "renamed"), vec!["C:\\Users\\hi\\renamed.md"]);

    // A folder rename changes one entry; the children follow.
    store.apply(slot, &[upsert(dir(12, 11, "Papers"))]);
    assert_eq!(
        sorted(find(&store, "report")),
        vec!["C:\\Users\\hi\\Papers\\report.txt", "C:\\Users\\hi\\Report-2.TXT"]
    );
    assert!(find(&store, "docs").is_empty());
    assert_eq!(find(&store, "papers"), vec!["C:\\Users\\hi\\Papers"]);
    assert_eq!(entries(&store, slot), before + 1);

    // A remove.
    store.apply(slot, &[FsChange::Remove { record: 23, seq: 1 }]);
    assert!(find(&store, "renamed").is_empty());
    assert_eq!(store.live_count(slot), 6);
    // A repeat of the same change does nothing more.
    store.apply(slot, &[FsChange::Remove { record: 23, seq: 1 }]);
    assert_eq!(store.live_count(slot), 6);
    // A stale remove (another sequence number) does nothing.
    store.apply(slot, &[FsChange::Remove { record: 20, seq: 9 }]);
    assert_eq!(exact(&store, "report.txt"), vec!["C:\\Users\\hi\\Papers\\report.txt"]);
    // The children of a renamed folder keep their old penalty until a
    // compaction computes it again; their places are always current.
    store.compact().expect("one tombstone");
    assert_places_match_paths(&store);
}

#[test]
fn a_rename_takes_an_entry_out_of_the_middle_of_a_name_chain() {
    // Three entries share a name; the middle one of the chain is renamed.
    let (store, slot) = store_with(vec![
        dir(10, 5, "a"),
        dir(11, 5, "b"),
        dir(12, 5, "c"),
        file(20, 10, "same.txt"),
        file(21, 11, "same.txt"),
        file(22, 12, "same.txt"),
    ]);
    store.apply(slot, &[upsert(file(21, 11, "other.txt"))]);
    assert_eq!(
        sorted(find(&store, "same.txt")),
        vec!["C:\\a\\same.txt", "C:\\c\\same.txt"]
    );
    store.apply(slot, &[upsert(file(22, 12, "other.txt"))]);
    store.apply(slot, &[upsert(file(20, 10, "other.txt"))]);
    assert!(find(&store, "same.txt").is_empty());
    assert_eq!(find(&store, "other.txt").len(), 3);
}

#[test]
fn descendants_of_a_removed_folder_are_dead_by_ancestry() {
    let (store, slot) = store_with(sample());
    store.apply(slot, &[FsChange::Remove { record: 12, seq: 1 }]);
    assert!(exact(&store, "report.txt").is_empty());
    assert!(find(&store, "budget").is_empty());
    assert!(find(&store, "docs").is_empty());
    // The other files stay.
    assert_eq!(find(&store, "report-2"), vec!["C:\\Users\\hi\\Report-2.TXT"]);
    assert!(!store.accepts_children(slot, 12));
    // A change below the dead folder is a remove.
    store.apply(slot, &[upsert(file(24, 12, "late.txt"))]);
    assert!(find(&store, "late").is_empty());
    // The folder comes back (a restore from the recycle bin): its children
    // come with it.
    store.apply(slot, &[upsert(dir(12, 11, "Docs"))]);
    assert_eq!(find(&store, "budget"), vec!["C:\\Users\\hi\\Docs\\budget.xlsx"]);
    assert!(store.accepts_children(slot, 12));
}

#[test]
fn a_move_under_an_excluded_or_unknown_parent_is_a_remove() {
    let (store, slot) = store_with({
        let mut nodes = sample();
        nodes.push(excluded(30, 11, "node_modules"));
        nodes.push(file(31, 30, "inside.js"));
        nodes
    });
    // The excluded folder is found by its name, and has no children.
    assert_eq!(store.live_count(slot), 7);
    assert_eq!(find(&store, "node_modules"), vec!["C:\\Users\\hi\\node_modules"]);
    assert!(find(&store, "inside").is_empty());
    assert!(!store.accepts_children(slot, 30));

    // A file that moves into the excluded folder is gone.
    store.apply(slot, &[upsert(file(21, 30, "Report-2.TXT"))]);
    assert!(find(&store, "report-2").is_empty());
    // A file that moves to an unknown folder is gone.
    store.apply(slot, &[upsert(file(22, 999, "budget.xlsx"))]);
    assert!(find(&store, "budget").is_empty());
    // A new file in an unknown folder is not stored.
    let count = entries(&store, slot);
    store.apply(slot, &[upsert(file(40, 999, "ghost.txt"))]);
    store.apply(slot, &[upsert(file(41, 30, "ghost2.txt"))]);
    assert_eq!(entries(&store, slot), count);
    assert!(find(&store, "ghost").is_empty());
    // A folder that moves into the excluded folder takes its files along.
    store.apply(slot, &[upsert(dir(12, 30, "Docs"))]);
    assert!(exact(&store, "report.txt").is_empty());
}

#[test]
fn a_folder_cannot_move_under_itself() {
    let (store, slot) = store_with(sample());
    // `Users` under its own descendant `Docs`: a stale or broken record.
    store.apply(slot, &[upsert(dir(10, 12, "Users"))]);
    assert!(find(&store, "report").is_empty());
    // The walk of the parent chains still ends.
    assert!(!store.accepts_children(slot, 10));
    assert!(store.accepts_children(slot, 5));
}

#[test]
fn a_reused_record_is_told_by_its_sequence_number() {
    let (store, slot) = store_with(vec![file(40, 5, "old.txt")]);
    let reused = FsNode { seq: 2, ..file(40, 5, "new.txt") };
    store.apply(slot, &[upsert(reused)]);
    assert!(find(&store, "old.txt").is_empty());
    assert_eq!(find(&store, "new.txt"), vec!["C:\\new.txt"]);
    // The remove of the first file arrives late.
    store.apply(slot, &[FsChange::Remove { record: 40, seq: 1 }]);
    assert_eq!(find(&store, "new.txt"), vec!["C:\\new.txt"]);
    store.apply(slot, &[FsChange::Remove { record: 40, seq: 2 }]);
    assert!(find(&store, "new.txt").is_empty());
    // The record number of the root and numbers past the limit are ignored.
    let count = entries(&store, slot);
    store.apply(
        slot,
        &[upsert(file(5, 5, "root.txt")), upsert(file(MAX_RECORD, 5, "huge.txt"))],
    );
    assert_eq!(entries(&store, slot), count);
}

#[test]
fn accepts_children_tells_live_folders() {
    let (store, slot) = store_with({
        let mut nodes = sample();
        nodes.push(excluded(30, 11, ".git"));
        nodes
    });
    assert!(store.accepts_children(slot, 5), "the root");
    assert!(store.accepts_children(slot, 12), "a folder");
    assert!(!store.accepts_children(slot, 20), "a file");
    assert!(!store.accepts_children(slot, 30), "an excluded folder");
    assert!(!store.accepts_children(slot, 999), "an unknown record");
    assert!(!store.accepts_children(slot + 1, 5), "an unknown volume");
    store.apply(slot, &[FsChange::Remove { record: 11, seq: 1 }]);
    assert!(!store.accepts_children(slot, 11), "a dead folder");
    assert!(!store.accepts_children(slot, 12), "below a dead folder");
}

#[test]
fn nodes_in_any_order_build_the_same_store() {
    let mut nodes = sample();
    let (ordered, _) = store_with(nodes.clone());
    nodes.reverse();
    let (reversed, slot) = store_with(nodes);
    for query in ["report", "budget", "docs", "hi", "txt"] {
        assert_eq!(sorted(find(&ordered, query)), sorted(find(&reversed, query)));
    }
    assert_eq!(reversed.live_count(slot), 6);
    assert_places_match_paths(&reversed);
    // Orphans and repeats are dropped.
    let (store, slot) = store_with(vec![
        file(20, 999, "orphan.txt"),
        file(21, 5, "a.txt"),
        file(21, 5, "again.txt"),
    ]);
    assert_eq!(store.live_count(slot), 1);
    assert_eq!(find(&store, "a.txt"), vec!["C:\\a.txt"]);
}

#[test]
fn location_penalties_come_from_the_chain() {
    let (store, slot) = store_with(vec![
        dir(10, 5, "Users"),
        dir(11, 10, "hi"),
        dir(12, 11, "app"),
        dir(13, 12, "node_modules"),
        dir(14, 13, "left-pad"),
        file(20, 14, "index.js"),
        file(21, 12, "index.js"),
        dir(15, 5, "Windows"),
        dir(16, 15, "System32"),
        file(22, 16, "index.js"),
        file(23, 11, "desktop.ini"),
    ]);
    assert_places_match_paths(&store);
    // The user's own file ranks first; Windows and node_modules follow.
    let found = find(&store, "index.js");
    assert_eq!(found[0], "C:\\Users\\hi\\app\\index.js");
    assert_eq!(found.len(), 3);
    // New entries get the same values from the chain.
    store.apply(slot, &[upsert(dir(17, 16, "drivers")), upsert(file(24, 17, "etc.txt"))]);
    assert_places_match_paths(&store);
    // A folder that moves gets its own values; the compaction that follows
    // computes its children's penalty again.
    store.apply(slot, &[upsert(dir(13, 11, "node_modules")), upsert(file(25, 11, "Thumbs.db"))]);
    store.apply(slot, &[FsChange::Remove { record: 25, seq: 1 }]);
    store.compact().expect("one tombstone");
    assert_places_match_paths(&store);
}

#[test]
fn compaction_drops_tombstones_and_keeps_the_results() {
    let (store, slot) = store_with({
        let mut nodes = vec![dir(10, 5, "a"), dir(11, 5, "b"), dir(12, 11, "deep")];
        for n in 0..200u64 {
            nodes.push(file(100 + n, 10, &format!("Report-{n:05}.txt")));
            nodes.push(file(400 + n, 11, &format!("Report-{n:05}.txt")));
            nodes.push(file(700 + n, 12, &format!("unique-{n}.md")));
        }
        nodes
    });
    // Single files, and a folder with its files (dead by ancestry).
    let mut changes = (0..30u64)
        .map(|n| FsChange::Remove { record: 100 + n * 3, seq: 1 })
        .collect::<Vec<_>>();
    changes.push(FsChange::Remove { record: 12, seq: 1 });
    store.apply(slot, &changes);

    let queries = ["report", "report-0001", "unique", "uniq 5", "txt", "rpt", ".md", "zzz", "deep"];
    let before = queries.map(|query| find(&store, query));
    let count = entries(&store, slot);
    assert!(find(&store, "unique").is_empty(), "the folder is dead");

    let compaction = store.compact().expect("compacted");
    assert_eq!(compaction.dropped, 30 + 1 + 200);
    assert_eq!(compaction.kept, count - 1 - compaction.dropped);
        assert_eq!(queries.map(|query| find(&store, query)), before);
    assert_eq!(entries(&store, slot), count - compaction.dropped);
    assert_places_match_paths(&store);
    // The record map follows the new numbers.
    store.apply(
        slot,
        &[upsert(file(101, 10, "Renamed.txt")), FsChange::Remove { record: 102, seq: 1 }],
    );
    assert_eq!(find(&store, "renamed"), vec!["C:\\a\\Renamed.txt"]);
    assert!(!store.accepts_children(slot, 12));
    // A file below the dropped folder is not stored.
    store.apply(slot, &[upsert(file(800, 12, "x.txt"))]);
    assert!(find(&store, "x.txt").is_empty());
    // The remove of record 102 left one tombstone; then nothing is left.
    assert!(store.compact().is_some());
    assert!(store.compact().is_none());
}

#[test]
fn changes_during_a_compaction_are_replayed() {
    let (store, slot) = store_with({
        let mut nodes = vec![dir(10, 5, "a"), dir(11, 5, "b")];
        for n in 0..50u64 {
            nodes.push(file(100 + n, 10, &format!("file-{n:03}.txt")));
        }
        nodes
    });
    store.apply(
        slot,
        &[FsChange::Remove { record: 100, seq: 1 }, FsChange::Remove { record: 101, seq: 1 }],
    );
    let frozen = store.freeze(|_| true).remove(0);
    let base = frozen.merged().expect("merged");
    assert_eq!(frozen.entries() - base.entries(), 2);
    // Changes that come before the swap: an insert, a remove of a copied
    // entry, a move, a new folder with a file, and a move below that folder.
    store.apply(
        slot,
        &[
            upsert(file(200, 10, "fresh.txt")),
            FsChange::Remove { record: 102, seq: 1 },
            upsert(file(103, 11, "moved.txt")),
            upsert(dir(12, 11, "newdir")),
            upsert(file(201, 12, "in-newdir.txt")),
            upsert(dir(11, 12, "b")),
        ],
    );
    // A folder cannot move below its own child: the last change is a remove.
    assert!(find(&store, "moved").is_empty());
    assert!(store.write().renew(&frozen, base).is_some());
    assert_eq!(find(&store, "fresh"), vec!["C:\\a\\fresh.txt"]);
    assert!(find(&store, "file-002").is_empty());
    assert!(find(&store, "moved").is_empty());
    assert!(find(&store, "in-newdir").is_empty());
    assert_eq!(find(&store, "file-").len(), 46);
    assert_places_match_paths(&store);
    // The next compaction can start.
    store.apply(slot, &[FsChange::Remove { record: 104, seq: 1 }]);
    assert!(store.compact().is_some());
}

#[test]
fn a_move_during_a_compaction_lands_under_a_new_parent() {
    let (store, slot) = store_with({
        let mut nodes = vec![dir(10, 5, "a"), dir(11, 5, "b")];
        nodes.extend((0..20u64).map(|n| file(100 + n, 10, &format!("file-{n:03}.txt"))));
        nodes.extend((0..20u64).map(|n| file(300 + n, 11, &format!("other-{n:03}.txt"))));
        nodes
    });
    store.apply(slot, &[FsChange::Remove { record: 100, seq: 1 }]);
    let frozen = store.freeze(|_| true).remove(0);
    let base = frozen.merged().expect("merged");
    // A new folder, and the folder `b` (with its files) moves below it.
    store.apply(slot, &[upsert(dir(12, 10, "newdir")), upsert(dir(11, 12, "b"))]);
    assert!(store.write().renew(&frozen, base).is_some());
    assert_eq!(find(&store, "other-005"), vec!["C:\\a\\newdir\\b\\other-005.txt"]);
    assert_eq!(find(&store, "other-").len(), 20);
    // A later compaction computes the penalty of the moved files again.
    store.apply(slot, &[FsChange::Remove { record: 101, seq: 1 }]);
    store.compact().expect("one tombstone");
    assert_places_match_paths(&store);
}

#[test]
fn a_replaced_volume_makes_a_running_compaction_obsolete() {
    let (store, slot) = store_with(sample());
    store.apply(slot, &[FsChange::Remove { record: 21, seq: 1 }]);
    let frozen = store.freeze(|_| true).remove(0);
    let base = frozen.merged().expect("merged");
    store.replace_volume(meta("vol-c", "C:\\"), vec![file(50, 5, "after.txt")]);
    assert!(store.write().renew(&frozen, base).is_none());
    assert_eq!(find(&store, "after"), vec!["C:\\after.txt"]);
    assert!(find(&store, "report").is_empty());
}

#[test]
fn ranking_prefers_exact_then_prefix_then_substring() {
    let (store, _) = store_with(vec![
        dir(10, 5, "docs"),
        file(20, 10, "my-readme-notes.txt"),
        file(21, 10, "readme.txt"),
        file(22, 10, "readme"),
        file(23, 10, "README.md"),
        file(24, 10, "unrelated.bin"),
    ]);
    assert_eq!(
        find(&store, "readme"),
        vec![
            "C:\\docs\\readme",
            "C:\\docs\\README.md",
            "C:\\docs\\readme.txt",
            "C:\\docs\\my-readme-notes.txt",
        ]
    );
    // A directory gets the folder bonus over a same-named file.
    let (store, _) = store_with(vec![dir(10, 5, "notes"), dir(11, 5, "x"), file(20, 11, "notes")]);
    assert_eq!(find(&store, "notes"), vec!["C:\\notes", "C:\\x\\notes"]);
}

#[test]
fn the_typo_pass_finds_a_misspelled_name_when_no_name_is_strong() {
    let (store, _) = store_with(vec![
        dir(10, 5, "Apps"),
        file(20, 10, "chrome.exe"),
        file(21, 10, "chip-remove.txt"),
        file(22, 10, "cargo.toml"),
    ]);
    let tokens = ["chrmoe"];
    let query = NameQuery::new("chrmoe", &tokens);
    let found = store.candidates(&query, 10, true, &|| false);
    assert_eq!(found.typos.len(), 1);
    assert_eq!(found.typos[0].0.display_path, "C:\\Apps\\chrome.exe");
    // "chip-remove" holds the letters in order: a scattered match, far
    // below the typo hit.
    assert_eq!(found.entries.len(), 1);
    assert_eq!(found.entries[0].display_path, "C:\\Apps\\chip-remove.txt");
    // Typos off: the scattered match only.
    let found = store.candidates(&query, 10, false, &|| false);
    assert!(found.typos.is_empty());
    assert_eq!(found.entries.len(), 1);
}

#[test]
fn two_volumes_search_together() {
    let store = FileStore::new();
    let c = store.replace_volume(meta("vol-c", "C:\\"), vec![file(10, 5, "same.txt")]);
    let d = store.replace_volume(meta("vol-d", "D:\\"), vec![dir(10, 5, "x"), file(11, 10, "same.txt")]);
    assert_ne!(c, d);
    assert_eq!(store.volume_slot("vol-d"), Some(d));
    assert_eq!(store.volume_slot("vol-z"), None);
    let tokens = ["same"];
    let query = NameQuery::new("same", &tokens);
    let found = store.candidates(&query, 10, false, &|| false);
    let ids = found
        .entries
        .iter()
        .map(|entry| entry.id)
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ids.len(), 2);
    assert_eq!(sorted(find(&store, "same")), vec!["C:\\same.txt", "D:\\x\\same.txt"]);
    // A change goes to its volume only.
    store.apply(d, &[FsChange::Remove { record: 11, seq: 1 }]);
    assert_eq!(find(&store, "same"), vec!["C:\\same.txt"]);
    // Removing and adding a volume.
    store.remove_volume("vol-c");
    assert!(find(&store, "same").is_empty());
    assert_eq!(store.volumes().len(), 1);
    let again = store.replace_volume(meta("vol-e", "E:\\"), vec![file(10, 5, "same.txt")]);
    assert_eq!(again, c, "the free slot is used");
}

#[test]
fn checkpoints_and_volume_metadata() {
    let (store, slot) = store_with(sample());
    assert_eq!(store.volumes(), vec![meta("vol-c", "C:\\")]);
    store.set_checkpoint(slot, 9, 12345);
    let volumes = store.volumes();
    assert_eq!((volumes[0].journal_id, volumes[0].next_usn), (9, 12345));
    store.apply_and_checkpoint(slot, &[upsert(file(60, 5, "z.txt"))], 9, 20000);
    assert_eq!(store.volumes()[0].next_usn, 20000);
    assert_eq!(find(&store, "z.txt").len(), 1);
    assert!(store.is_dirty());
}

#[test]
fn a_cancelled_search_returns_nothing() {
    let (store, _) = store_with(sample());
    let tokens = ["report"];
    let query = NameQuery::new("report", &tokens);
    let found = store.candidates(&query, 10, true, &|| true);
    assert!(found.entries.is_empty() && found.typos.is_empty());
}

#[test]
fn the_snapshot_round_trips() {
    let temp = TempDir::new();
    let path = temp.0.join("file-index.bin");
    let store = FileStore::new();
    let c = store.replace_volume(meta("vol-c", "C:\\"), {
        let mut nodes = sample();
        nodes.push(excluded(30, 11, "node_modules"));
        nodes.push(file(31, 11, "Ünïcode-Näme.TXT"));
        nodes
    });
    store.replace_volume(
        VolumeMeta { backend: VolumeBackend::Walk, ..meta("vol-d", "D:\\") },
        vec![dir(10, 5, "x"), file(11, 10, "report.txt")],
    );
    store.apply(c, &[FsChange::Remove { record: 22, seq: 1 }]);
    store.set_checkpoint(c, 77, 4242);

    let size = store.save(&path).expect("save");
    assert_eq!(size, std::fs::metadata(&path).unwrap().len());

    let loaded = FileStore::load(&path).expect("load");
    assert_eq!(loaded.volumes(), store.volumes());
    assert_eq!(loaded.volume_slot("vol-d"), store.volume_slot("vol-d"));
    for query in ["report", "budget", "node_modules", "ünïcode", "x", "docs", "txt"] {
        assert_eq!(find(&loaded, query), find(&store, query), "query {query}");
    }
    assert_eq!(loaded.live_count(c), store.live_count(c));
    assert!(!loaded.accepts_children(c, 30));
    assert!(loaded.accepts_children(c, 12));
    // The loaded store takes changes and compacts.
    loaded.apply(
        c,
        &[upsert(file(70, 12, "after-load.txt")), FsChange::Remove { record: 20, seq: 1 }],
    );
    assert_eq!(find(&loaded, "after-load"), vec!["C:\\Users\\hi\\Docs\\after-load.txt"]);
    assert_eq!(exact(&loaded, "report.txt"), vec!["D:\\x\\report.txt"]);
    loaded.compact();
    assert_eq!(find(&loaded, "after-load").len(), 1);
    assert_places_match_paths(&loaded);

    let path = temp.0.join("second.bin");
    loaded.save(&path).expect("save again");
    assert_eq!(find(&FileStore::load(&path).unwrap(), "after-load").len(), 1);
}

#[test]
fn an_empty_store_round_trips() {
    let temp = TempDir::new();
    let path = temp.0.join("empty.bin");
    FileStore::new().save(&path).expect("save");
    let loaded = FileStore::load(&path).expect("load");
    assert!(loaded.volumes().is_empty());
}

#[test]
fn places_stop_at_the_limit_and_follow_a_folder_rename() {
    let name = "x".repeat(250);
    let mut nodes = Vec::new();
    let mut parent = 5;
    for depth in 0..300u64 {
        nodes.push(dir(10 + depth, parent, &name));
        parent = 10 + depth;
    }
    nodes.push(dir(400, 5, "top"));
    nodes.push(file(401, 400, "f.txt"));
    // 300 folders of 251 bytes are more than 0xffff bytes.
    let (store, slot) = store_with(nodes);
    assert_places_match_paths(&store);
    // A folder rename changes the places of its children at once.
    store.apply(slot, &[upsert(dir(400, 5, "a-much-longer-name"))]);
    assert_places_match_paths(&store);
}

#[test]
fn sparse_high_mft_records_do_not_bloat_memory() {
    let (store, slot) = store_with(vec![
        dir(50_000_000, 5, "SparseDir"),
        file(50_000_001, 50_000_000, "sparse-file.txt"),
    ]);
    // The filter of the names has a table of 40 KB, whatever their number.
    assert!(store.memory_bytes() < 60_000, "got {} bytes", store.memory_bytes());
    assert_eq!(find(&store, "sparse-file"), vec!["C:\\SparseDir\\sparse-file.txt"]);
    store.apply(slot, &[FsChange::Remove { record: 50_000_001, seq: 1 }]);
    assert!(find(&store, "sparse-file").is_empty());
}

/// The display path of every live entry, sorted.
pub(super) fn all_paths(store: &FileStore) -> Vec<String> {
    let inner = store.read();
    let mut paths = Vec::new();
    for segment in inner.segments() {
        for entry in 1..segment.entries() {
            if segment.flags_of(entry) & FLAG_DEAD == 0 && segment.parent_alive(entry) {
                paths.push(segment.path_of(entry as u32));
            }
        }
    }
    paths.sort();
    paths
}

/// Names that differ only in case, in several folders, and some that do not.
fn case_nodes() -> Vec<FsNode> {
    vec![
        dir(10, 5, "Docs"),
        dir(11, 5, "docs"),
        dir(12, 5, "DOCS"),
        file(20, 10, "Readme.md"),
        file(21, 11, "readme.md"),
        file(22, 12, "README.MD"),
        file(23, 12, "README.MD"),
        file(24, 10, "Ünïcode-Näme.TXT"),
        file(25, 11, "plain.txt"),
    ]
}

#[test]
fn names_that_differ_only_in_case_stay_distinct() {
    let (store, _) = store_with(case_nodes());
    assert_eq!(
        sorted(find(&store, "readme")),
        vec!["C:\\DOCS\\README.MD", "C:\\DOCS\\README.MD", "C:\\Docs\\Readme.md", "C:\\docs\\readme.md"]
    );
    assert_eq!(
        all_paths(&store),
        vec![
            "C:\\DOCS",
            "C:\\DOCS\\README.MD",
            "C:\\DOCS\\README.MD",
            "C:\\Docs",
            "C:\\Docs\\Readme.md",
            "C:\\Docs\\Ünïcode-Näme.TXT",
            "C:\\docs",
            "C:\\docs\\plain.txt",
            "C:\\docs\\readme.md",
        ]
    );
    assert_places_match_paths(&store);
}

#[test]
fn a_rename_between_plain_and_variant_changes_only_the_exact_name() {
    let (store, slot) = store_with(case_nodes());
    store.apply(
        slot,
        &[
            upsert(file(20, 10, "readme.md")), // variant -> plain
            upsert(file(21, 11, "ReadMe.md")), // plain -> a new variant
            upsert(file(22, 12, "Readme.md")), // variant -> an old variant
        ],
    );
    assert_eq!(
        sorted(find(&store, "readme")),
        vec!["C:\\DOCS\\README.MD", "C:\\DOCS\\Readme.md", "C:\\Docs\\readme.md", "C:\\docs\\ReadMe.md"]
    );
    assert_places_match_paths(&store);
}

#[test]
fn compaction_keeps_the_exact_names_of_the_entries_it_keeps() {
    let (store, slot) = store_with(case_nodes());
    let before_paths = all_paths(&store);
    // Drop the only entries that use the variants "Docs", "Readme.md" and
    // "Ünïcode-Näme.TXT": the folder is dead, and so are its files.
    store.apply(slot, &[FsChange::Remove { record: 10, seq: 1 }]);
    let compaction = store.compact().expect("compacted");
    assert_eq!(compaction.dropped, 3);
    let after_paths = all_paths(&store);
    assert_eq!(
        after_paths,
        before_paths
            .iter()
            .filter(|path| !path.starts_with("C:\\Docs"))
            .cloned()
            .collect::<Vec<_>>()
    );
    assert_eq!(
        sorted(find(&store, "readme")),
        vec!["C:\\DOCS\\README.MD", "C:\\DOCS\\README.MD", "C:\\docs\\readme.md"]
    );
    assert_places_match_paths(&store);
    // A new variant after the compaction is found and kept apart.
    store.apply(slot, &[upsert(file(30, 11, "ReadMe.MD"))]);
    assert!(find(&store, "readme").contains(&"C:\\docs\\ReadMe.MD".to_string()));
    assert_places_match_paths(&store);
}

#[test]
fn the_snapshot_keeps_case_variants() {
    let temp = TempDir::new();
    let path = temp.0.join("file-index.bin");
    let (store, slot) = store_with(case_nodes());
    store.save(&path).expect("save");
    let loaded = FileStore::load(&path).expect("load");
    assert_eq!(all_paths(&loaded), all_paths(&store));
    assert_eq!(find(&loaded, "readme"), find(&store, "readme"));
    // The loaded store takes an old variant again, and a new one.
    loaded.apply(slot, &[upsert(file(40, 11, "Readme.md")), upsert(file(41, 11, "ReadMe.md"))]);
    let found = find(&loaded, "readme");
    assert!(found.contains(&"C:\\docs\\Readme.md".to_string()), "{found:?}");
    assert!(found.contains(&"C:\\docs\\ReadMe.md".to_string()), "{found:?}");
    assert_places_match_paths(&loaded);
}

/// The journal reader tells the UI to refresh its results only when a batch
/// changed an entry: build churn in excluded or unknown folders changes none.
#[test]
fn apply_reports_whether_an_entry_changed() {
    let (store, slot) = store_with({
        let mut nodes = sample();
        nodes.push(excluded(30, 11, "target"));
        nodes
    });
    // Records of an excluded folder, an unknown parent, a stale remove.
    let churn = [
        upsert(file(40, 30, "build.o")),
        upsert(file(41, 999, "ghost.txt")),
        FsChange::Remove { record: 40, seq: 1 },
        FsChange::Remove { record: 20, seq: 9 },
    ];
    assert!(!store.apply_and_checkpoint(slot, &churn, 7, 200));
    assert_eq!(store.volumes()[0].next_usn, 200, "the checkpoint still moves");
    // The same name and place again changes nothing.
    assert!(!store.apply(slot, &[upsert(file(20, 12, "report.txt"))]));
    assert!(store.apply(slot, &[upsert(file(23, 12, "new.md"))]));
    assert!(store.apply(slot, &[upsert(file(23, 12, "renamed.md"))]));
    assert!(store.apply(slot, &[FsChange::Remove { record: 23, seq: 1 }]));
}

#[test]
fn sorted_pruned_search_matches_brute_force() {
    let mut nodes = vec![
        dir(10, 5, "Users"),
        dir(11, 10, "hi"),
        dir(12, 11, "node_modules"),
        dir(13, 5, "Windows"),
        dir(14, 11, "png"),
    ];
    let exts = ["png", "dll", "rs", "txt", "md"];
    let mut rec = 100u64;
    for i in 0..2500u64 {
        let parent = match i % 4 {
            0 => 11,
            1 => 12,
            2 => 13,
            _ => 10,
        };
        let ext = exts[(i % exts.len() as u64) as usize];
        let name = if i % 17 == 0 {
            format!("icon.{ext}")
        } else if i % 19 == 0 {
            format!("item-{:04}.{ext}", i % 40)
        } else {
            format!("file-{i:05}.{ext}")
        };
        nodes.push(file(rec, parent, &name));
        rec += 1;
    }
    // Same name as both a directory and a file to verify directory bonus handling.
    nodes.push(dir(rec, 11, "item-0005.png"));
    rec += 1;
    nodes.push(file(rec, 11, "Ünïcode-file.png"));

    let (store, slot) = store_with(nodes);
    // Add live delta entries (both a reused base name as a dir and a brand-new delta name).
    store.apply(
        slot,
        &[
            upsert(dir(90_000, 11, "icon.png")),
            upsert(file(90_001, 11, "delta-fresh.png")),
            FsChange::Remove { record: 100, seq: 1 },
        ],
    );

    let temp = TempDir::new();
    store.save_and_map_in(&temp.0).expect("save");

    // Re-add one more delta entry after mapping so both Base and Delta are exercised.
    store.apply(slot, &[upsert(file(90_002, 11, "post-map.png"))]);

    let queries = ["png", "icon", "item-0005", "file", "dll", "ui", "delta", "ünïcode", "post"];
    for q in queries {
        let tokens: Vec<&str> = q.split_whitespace().collect();
        let parsed = NameQuery::new(q, &tokens);
        let limit = 8;
        let got: Vec<String> = store
            .candidates(&parsed, limit, false, &|| false)
            .entries
            .into_iter()
            .map(|e| e.display_path)
            .collect();

        // Independent brute-force reference over every live entry in the store.
        let inner = store.read();
        let mut brute: Vec<Hit> = Vec::new();
        for seg in inner.segments() {
            for entry in 1..seg.entries() {
                let flags = seg.flags_of(entry);
                if flags & FLAG_DEAD != 0 || !seg.parent_alive(entry) {
                    continue;
                }
                let lower_id = seg.name_of(entry);
                let mut names = seg.names();
                let text = names.text(lower_id as usize);
                if !parsed.admits(text) {
                    continue;
                }
                let is_dir = flags & FLAG_DIRECTORY != 0;
                let Some(ns) = name_score(text, is_dir, &tokens, q) else {
                    continue;
                };
                let score = ns - i32::from(flags & FLAG_PENALTY_MASK) * PENALTY_STEP;
                brute.push(Hit {
                    score,
                    index: entry as u32,
                    name: lower_id,
                    seg: seg.slot,
                    typo: false,
                    places: seg.places_of(entry as u32),
                });
            }
        }
        brute.sort_unstable_by(|a, b| inner.compare(a, b));
        brute.truncate(limit);
        let expected: Vec<String> = brute
            .iter()
            .map(|h| inner.seg(h.seg).path_of(h.index))
            .collect();

        assert_eq!(got, expected, "pruned search diverged from brute force on query {q:?}");
    }
}

// ---------------------------------------------------------------------------
// Saves, the change log, and stops in the middle
// ---------------------------------------------------------------------------

/// The live state: every path, the cursors, and a search.
fn state(store: &FileStore) -> (Vec<String>, Vec<(u64, i64)>, Vec<String>) {
    let cursors = store.volumes().iter().map(|meta| (meta.journal_id, meta.next_usn)).collect();
    (all_paths(store), cursors, sorted(find(store, "report")))
}

pub(super) fn load_in(dir: &TempDir) -> FileStore {
    FileStore::load_fast_in(&dir.0).expect("load").0
}

fn log_path(snapshot: &Path) -> PathBuf {
    snapshot.with_extension("log")
}

/// A saved store, and the changes that go to the log in three saves.
pub(super) fn saved_store() -> (TempDir, FileStore, VolumeSlot, PathBuf) {
    let temp = TempDir::new();
    let (store, slot) = store_with(sample());
    let first = store.save_in(&temp.0).expect("the first save");
    assert!(first.full, "there is no file to add to");
    (temp, store, slot, first.snapshot)
}

fn log_steps() -> [Vec<FsChange>; 3] {
    [
        vec![upsert(file(80, 12, "Report-new.md")), FsChange::Remove { record: 22, seq: 1 }],
        vec![upsert(dir(12, 11, "Papers")), upsert(excluded(81, 11, ".git"))],
        vec![upsert(file(80, 11, "Report-moved.md")), upsert(file(82, 12, "Ünïcode.TXT"))],
    ]
}

#[test]
fn a_save_of_few_changes_adds_only_them_to_the_log() {
    let (temp, store, slot, snapshot) = saved_store();
    assert_eq!((store.memory_bytes(), store.is_dirty()), (0, false), "the base is mapped");
    let before = std::fs::read(&snapshot).unwrap();
    for (step, changes) in log_steps().iter().enumerate() {
        store.apply_and_checkpoint(slot, changes, 7, 200 + step as i64);
        assert!(store.is_dirty());
        let saved = store.save_in(&temp.0).expect("save");
        assert!(!saved.full && (40..200).contains(&saved.bytes), "{saved:?}");
        assert!(!store.is_dirty());
        assert_eq!(state(&load_in(&temp)), state(&store));
    }
    assert_eq!(std::fs::read(&snapshot).unwrap(), before, "a snapshot never changes");
    // A cursor that moved alone is worth a frame; nothing new is worth none.
    store.advance_checkpoint(slot, 7, 999);
    assert_eq!(store.save_in(&temp.0).expect("save").bytes, 28);
    assert_eq!(load_in(&temp).volumes()[0].next_usn, 999);
    assert_eq!(store.save_in(&temp.0).expect("save").bytes, 0);
    // A loaded store goes on with the same log.
    let loaded = load_in(&temp);
    assert!(!loaded.is_dirty());
    loaded.apply(slot, &[upsert(file(90, 5, "after-load.txt"))]);
    assert!(!loaded.save_in(&temp.0).expect("save").full);
    assert_eq!(state(&load_in(&temp)), state(&loaded));
    // A full save drops the log and the old snapshot.
    let (next, _) = loaded.save_and_map_in(&temp.0).expect("a full save");
    assert_ne!(next, snapshot);
    assert!(!log_path(&next).exists());
    assert_eq!(loaded.overlay_len(), 0);
    assert_eq!(state(&load_in(&temp)), state(&loaded));
    drop((store, loaded));
    load_in(&temp);
    assert!(!snapshot.exists() && !log_path(&snapshot).exists(), "old files go when nothing maps them");
}

/// Every length that a torn write can leave, and every flipped byte.
#[test]
fn a_torn_or_damaged_log_gives_the_frames_before_the_damage() {
    let (temp, store, slot, snapshot) = saved_store();
    let mut states = vec![state(&store)];
    let mut ends = vec![0usize];
    for (step, changes) in log_steps().iter().enumerate() {
        store.apply_and_checkpoint(slot, changes, 7, 200 + step as i64);
        store.save_in(&temp.0).expect("save");
        states.push(state(&store));
        ends.push(std::fs::metadata(log_path(&snapshot)).unwrap().len() as usize);
    }
    drop(store);
    let good = std::fs::read(log_path(&snapshot)).unwrap();
    let frames_before = |length: usize| ends.iter().filter(|&&end| end <= length).count() - 1;
    for length in 0..=good.len() {
        std::fs::write(log_path(&snapshot), &good[..length]).unwrap();
        assert_eq!(state(&load_in(&temp)), states[frames_before(length)], "cut at {length}");
        // A crash can leave zeros where the frame should be.
        let mut zeros = good[..length].to_vec();
        zeros.resize(good.len() + 50, 0);
        std::fs::write(log_path(&snapshot), &zeros).unwrap();
        let loaded = load_in(&temp);
        assert_eq!(state(&loaded), states[frames_before(length)], "zeros from {length}");
        // The next save writes over the damage.
        loaded.apply_and_checkpoint(slot, &[upsert(file(95, 5, "after-crash.txt"))], 7, 500);
        assert!(!loaded.save_in(&temp.0).expect("save").full);
        assert_eq!(state(&load_in(&temp)), state(&loaded), "after a save over the damage at {length}");
    }
    for position in 0..good.len() {
        let mut bytes = good.clone();
        bytes[position] ^= 0x41;
        std::fs::write(log_path(&snapshot), &bytes).unwrap();
        // The reserved field of the header is the only part that is not read
        // back as it was: the log of an unknown writer is ignored as a whole.
        assert_eq!(state(&load_in(&temp)), states[frames_before(position)], "byte {position} changed");
    }
}

#[test]
fn a_log_of_another_snapshot_is_ignored() {
    let (temp, store, slot, first) = saved_store();
    store.apply(slot, &log_steps()[0]);
    store.save_in(&temp.0).expect("save");
    let old_state = state(&store);
    let (old_snapshot, old_log) = (std::fs::read(&first).unwrap(), std::fs::read(log_path(&first)).unwrap());
    let old_pointer = std::fs::read(temp.0.join(SNAPSHOT_CURRENT_FILE)).unwrap();
    store.apply(slot, &log_steps()[1]);
    let (second, _) = store.save_and_map_in(&temp.0).expect("a full save");
    let new_state = state(&store);

    // The new snapshot with the old log under its name.
    std::fs::write(log_path(&second), &old_log).unwrap();
    assert_eq!(state(&load_in(&temp)), new_state);
    // The live store starts its own log over it.
    store.apply(slot, &log_steps()[2]);
    assert!(!store.save_in(&temp.0).expect("save").full);
    assert_eq!(state(&load_in(&temp)), state(&store));
    let new_log = std::fs::read(log_path(&second)).unwrap();
    drop(store);

    // The old snapshot with the new log.
    std::fs::write(&first, &old_snapshot).unwrap();
    std::fs::write(log_path(&first), &new_log).unwrap();
    std::fs::write(temp.0.join(SNAPSHOT_CURRENT_FILE), &old_pointer).unwrap();
    let base_state = state(&FileStore::load(&first).expect("load"));
    assert_ne!(base_state, old_state);
    assert!(base_state.0.contains(&"C:\\Users\\hi\\Docs\\budget.xlsx".to_string()));
}

/// The points where a full save can stop.
#[test]
fn a_full_save_that_stops_leaves_the_old_files() {
    let (temp, store, slot, first) = saved_store();
    store.apply_and_checkpoint(slot, &log_steps()[0], 7, 300);
    store.save_in(&temp.0).expect("save");
    let wanted = state(&store);
    let pointer = std::fs::read(temp.0.join(SNAPSHOT_CURRENT_FILE)).unwrap();
    let files = [std::fs::read(&first).unwrap(), std::fs::read(log_path(&first)).unwrap()];
    let (second, _) = store.save_and_map_in(&temp.0).expect("a full save");
    let whole = std::fs::read(&second).unwrap();
    drop(store);
    // Half of the new file, or all of it, but not yet the pointer.
    for length in [0, 10, whole.len() / 2, whole.len()] {
        std::fs::write(&first, &files[0]).unwrap();
        std::fs::write(log_path(&first), &files[1]).unwrap();
        std::fs::write(&second, &whole[..length]).unwrap();
        std::fs::write(temp.0.join(SNAPSHOT_CURRENT_FILE), &pointer).unwrap();
        assert_eq!(state(&load_in(&temp)), wanted, "stopped at {length}");
        assert!(!second.exists(), "the part of a file is deleted");
    }
    // A pointer to nothing: the index is built again.
    std::fs::write(temp.0.join(SNAPSHOT_CURRENT_FILE), b"file-index.1-1.bin").unwrap();
    assert!(FileStore::load_fast_in(&temp.0).is_err());
    std::fs::write(temp.0.join(SNAPSHOT_CURRENT_FILE), b"..\\file-index.bin").unwrap();
    assert!(FileStore::load_fast_in(&temp.0).is_err());
}

#[test]
fn a_save_that_fails_loses_nothing() {
    let (temp, store, slot, first) = saved_store();
    store.apply_and_checkpoint(slot, &log_steps()[0], 7, 300);
    store.save_in(&temp.0).expect("save");
    // Somebody deletes the log: the next save writes everything.
    std::fs::remove_file(log_path(&first)).unwrap();
    store.apply_and_checkpoint(slot, &log_steps()[1], 7, 301);
    assert!(store.save_in(&temp.0).expect("save").full);
    assert_eq!(state(&load_in(&temp)), state(&store));

    // The pointer cannot be written: the live store stays, and so do the files.
    let before = state(&load_in(&temp));
    let blocked = TempDir::new();
    std::fs::create_dir_all(blocked.0.join(SNAPSHOT_CURRENT_FILE)).unwrap();
    store.apply_and_checkpoint(slot, &log_steps()[2], 7, 302);
    let live = state(&store);
    assert!(store.save_in(&blocked.0).is_err());
    assert!(store.is_dirty());
    assert_eq!(state(&store), live);
    assert_eq!(state(&load_in(&temp)), before);
    assert_eq!(std::fs::read_dir(&blocked.0).unwrap().count(), 1, "no file is left");
    // The old snapshot and its log go on, with the changes of the failed save.
    assert!(!store.save_in(&temp.0).expect("save").full);
    assert_eq!(state(&load_in(&temp)), live);
}

#[test]
fn a_new_or_removed_volume_needs_a_new_snapshot() {
    let (temp, store, slot, _) = saved_store();
    let other = store.replace_volume(meta("vol-d", "D:\\"), vec![file(10, 5, "report-d.txt")]);
    assert!(store.save_in(&temp.0).expect("save").full);
    // Two volumes share the log.
    store.apply_and_checkpoint(other, &[upsert(file(11, 5, "report-e.txt"))], 7, 400);
    store.apply_and_checkpoint(slot, &log_steps()[0], 7, 401);
    assert!(!store.save_in(&temp.0).expect("save").full);
    assert_eq!(state(&load_in(&temp)), state(&store));
    store.remove_volume("vol-c");
    assert!(store.save_in(&temp.0).expect("save").full);
    assert_eq!(state(&load_in(&temp)), state(&store));
    // The free slot stays free: the volume keeps its number.
    store.apply(other, &[upsert(file(12, 5, "report-f.txt"))]);
    assert!(!store.save_in(&temp.0).expect("save").full);
    assert_eq!(state(&load_in(&temp)), state(&store));
}

#[test]
fn a_large_overlay_or_many_hidden_entries_need_a_new_snapshot() {
    let temp = TempDir::new();
    let (store, slot) = store_with({
        let mut nodes = vec![dir(10, 5, "gone"), dir(11, 5, "stays")];
        nodes.extend((0..12_000u64).map(|n| file(100 + n, 10, &format!("item-{n}.dat"))));
        nodes
    });
    store.save_in(&temp.0).expect("save");
    // One change hides 12,000 entries. A search that meets them asks for a new base.
    store.apply(slot, &[FsChange::Remove { record: 10, seq: 1 }]);
    assert!(!store.save_in(&temp.0).expect("save").full);
    assert!(find(&store, "item").is_empty());
    assert!(store.save_in(&temp.0).expect("save").full);
    assert_eq!(entries(&store, slot), 2);

    let many: Vec<FsChange> =
        (0..=MAX_OVERLAY as u64).map(|n| upsert(file(20_000 + n, 11, &format!("new-{n}.o")))).collect();
    store.apply(slot, &many);
    assert!(store.save_in(&temp.0).expect("save").full);
    assert_eq!((store.overlay_len(), store.memory_bytes()), (0, 0));
    assert_eq!(store.live_count(slot), 1 + many.len() as u64);
}

#[test]
fn a_burst_without_saves_is_merged_in_memory() {
    let (store, slot) = store_with(vec![dir(10, 5, "build")]);
    let many: Vec<FsChange> = (0..=MAX_OVERLAY_WITHOUT_SAVE as u64)
        .map(|n| upsert(file(100 + n % 90_000, 10, &format!("{}.o", n / 90_000))))
        .chain((0..MAX_OVERLAY_WITHOUT_SAVE as u64).map(|n| upsert(file(200_000 + n, 10, "x.o"))))
        .collect();
    store.apply(slot, &many);
    assert_eq!(store.overlay_len(), 0);
    assert_eq!(store.live_count(slot), 90_001 + MAX_OVERLAY_WITHOUT_SAVE as u64);
}

#[test]
fn a_batch_with_no_effect_leaves_the_store_clean() {
    let (temp, store, slot, _) = saved_store();
    // Removes of unknown ids (records of an excluded folder), a stale remove
    // (another sequence number), and an upsert that changes nothing.
    let changes = [
        FsChange::Remove { record: 900, seq: 1 },
        FsChange::Remove { record: 901, seq: 3 },
        FsChange::Remove { record: 20, seq: 9 },
        upsert(file(20, 12, "report.txt")),
        upsert(node(902, 999, "orphan.txt", false)),
    ];
    store.apply_and_checkpoint(slot, &changes, 7, 150);
    assert!(!store.is_dirty());
    // The checkpoint still moves, so the next save keeps it.
    assert_eq!(store.volumes()[0].next_usn, 150);
    // A real change sets the flag.
    store.apply(slot, &[FsChange::Remove { record: 20, seq: 1 }]);
    assert!(store.is_dirty());
    // A remove of an entry that is already dead has no effect.
    store.save_in(&temp.0).expect("save");
    store.apply(slot, &[FsChange::Remove { record: 20, seq: 1 }]);
    assert!(!store.is_dirty());
}

#[test]
fn changes_during_a_full_save_are_in_the_store_and_in_the_next_save() {
    let temp = TempDir::new();
    let (store, slot) = store_with(sample());
    let stop = std::sync::atomic::AtomicBool::new(false);
    let written = std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let mut written = 0u64;
            while !stop.load(AtomicOrdering::Relaxed) || written < 50 {
                store.apply(slot, &[upsert(file(1_000 + written, 12, &format!("busy-{written:06}.txt")))]);
                written += 1;
                std::thread::sleep(Duration::from_micros(200));
            }
            written
        });
        for save in 0..12 {
            if save % 3 == 0 {
                store.save_and_map_in(&temp.0).expect("a full save");
            } else {
                store.save_in(&temp.0).expect("save");
            }
            assert!(store.mapped_bytes() > 0, "the base stayed in private memory");
        }
        stop.store(true, AtomicOrdering::Relaxed);
        writer.join().expect("writer")
    });
    let busy = |store: &FileStore| {
        store.paths_below("C:\\").iter().filter(|(path, _)| path.contains("busy-")).count() as u64
    };
    assert_eq!(busy(&store), written, "a change was lost in a swap");
    store.save_in(&temp.0).expect("the last save");
    assert!(!store.is_dirty());
    assert_eq!(busy(&load_in(&temp)), written);
}

// ---------------------------------------------------------------------------
// Random changes
// ---------------------------------------------------------------------------

pub(super) struct Random(pub(super) u64);

impl Random {
    pub(super) fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(0x1405_7b7e_f767_814f);
        (self.0 >> 33) % limit
    }
}

/// What the journal reader gives for a record that changed on the disk. `seq`:
/// of the file that had the record. A folder that the store does not look into
/// comes with a walk of everything in it.
fn feed(store: &FileStore, slot: VolumeSlot, disk: &std::collections::BTreeMap<u64, FsNode>, record: u64, seq: u16) -> Vec<FsChange> {
    let Some(node) = disk.get(&record).filter(|node| store.accepts_children(slot, node.parent_record)) else {
        return vec![FsChange::Remove { record, seq }];
    };
    let mut found = vec![node.clone()];
    if node.is_dir && !store.accepts_children(slot, record) {
        let mut at = 0;
        while let Some(folder) = found.get(at).map(|node| node.record) {
            found.extend(disk.values().filter(|node| node.parent_record == folder).cloned());
            at += 1;
        }
    }
    found.into_iter().map(FsChange::Upsert).collect()
}

/// The same changes of a disk on a store that only collects them, and on one that
/// is saved, merged and loaded again all the time, also while changes come. Both
/// have to stay equal.
#[test]
fn saves_and_merges_change_no_result() {
    let names = ["Report", "report", "REPORT", "readme.md", "README.md", "ReadMe.md", "Straße", "ÉTÉ", "0123456789abcdef", "a"];
    for seed in 0..12u64 {
        let mut random = Random(seed * 77 + 5);
        let temp = TempDir::new();
        let mut nodes: Vec<FsNode> =
            (10..40).map(|r| dir(r, if r < 14 { 5 } else { 10 + r % 4 }, &format!("Dir{}", r % 9))).collect();
        nodes.push(excluded(9, 5, "node_modules"));
        nodes.extend((100..400).map(|r| file(r, 10 + r % 30, names[r as usize % names.len()])));
        let mut disk: std::collections::BTreeMap<u64, FsNode> =
            nodes.iter().map(|node| (node.record, node.clone())).collect();
        let (plain, slot) = store_with(nodes.clone());
        let (mut moving, _) = store_with(nodes);
        let mut seqs: std::collections::HashMap<u64, u16> = Default::default();
        // A merge that has started and not ended.
        let mut window: Option<(Segment, Arc<Base>)> = None;
        let (mut returned, mut windows) = (0, 0);
        for step in 0..400i64 {
            let is_dir = random.below(3) == 0;
            let record = if is_dir { 10 + random.below(40) } else { 100 + random.below(500) };
            let seq = *seqs.entry(record).or_insert(1);
            let is_empty = !disk.values().any(|node| node.parent_record == record);
            if random.below(4) == 0 && is_empty {
                // The next file of this record is another one.
                if disk.remove(&record).is_some() {
                    seqs.insert(record, seq + 1);
                }
            } else {
                // 9 is excluded, and 999 is outside of the index.
                let parent = match random.below(8) {
                    0 | 1 => 999,
                    2 => 9,
                    3 => 5,
                    _ => 10 + random.below(40),
                };
                let mut above = parent;
                while let Some(node) = disk.get(&above).filter(|_| above != record) {
                    above = node.parent_record;
                }
                let missing = parent < 999 && parent != 5 && !disk.contains_key(&parent);
                if above == record || missing {
                    continue;
                }
                let name = match random.below(4) {
                    0 => format!("new-{}.TXT", random.below(50)),
                    1 => format!("New-{}.txt", random.below(50)),
                    _ => names[random.below(names.len() as u64) as usize].to_string(),
                };
                disk.insert(record, FsNode { seq, ..node(record, parent, &name, is_dir) });
            }
            let changes = feed(&plain, slot, &disk, record, seq);
            returned += usize::from(is_dir && changes.len() > 1);
            plain.apply_and_checkpoint(slot, &changes, 7, step);
            moving.apply_and_checkpoint(slot, &feed(&moving, slot, &disk, record, seq), 7, step);
            match (random.below(30), window.take()) {
                (0..3, Some((frozen, base))) => {
                    let mut inner = moving.write();
                    inner.renew(&frozen, base).expect("the merge ends");
                    inner.on_disk = None;
                    windows += 1;
                }
                (_, open @ Some(_)) => window = open,
                (0..3, None) => {
                    let frozen = moving.freeze(|_| true).remove(0);
                    let base = frozen.merged().expect("merged");
                    window = Some((frozen, base));
                }
                (3, None) => drop(moving.compact()),
                (4, None) => drop(moving.save_and_map_in(&temp.0).expect("a full save")),
                (5..9, None) => drop(moving.save_in(&temp.0).expect("save")),
                (9, None) => {
                    moving.save_in(&temp.0).expect("save");
                    moving = load_in(&temp);
                }
                _ => {}
            }
            assert!(all_paths(&moving) == all_paths(&plain), "seed {seed} step {step}");
            if step % 20 == 0 {
                for query in ["report", "readme", "new", "straße", "0123456789", "dir3", "a"] {
                    let same = sorted(find(&moving, query)) == sorted(find(&plain, query));
                    assert!(same, "seed {seed} step {step} {query}");
                }
            }
        }
        assert!(returned > 5 && windows > 2, "{returned} folders came back, {windows} merges with changes");
        moving.write().thaw();
        moving.compact();
        plain.compact();
        assert!(all_paths(&moving) == all_paths(&plain), "seed {seed}");
        assert_places_match_paths(&moving);
        assert_places_match_paths(&plain);
    }
}

/// The lists of changes have a limit. Past it a save or a merge starts again.
#[test]
fn more_changes_than_the_lists_can_hold_are_not_lost() {
    let (temp, store, slot, _) = saved_store();
    let frozen = store.freeze(|_| true).remove(0);
    let base = frozen.merged().expect("merged");
    let long = "x".repeat(240);
    // More than 8 MB.
    let many: Vec<FsChange> = (0..36_000).map(|n| upsert(file(1_000 + n, 12, &format!("{long}-{n}")))).collect();
    store.apply_and_checkpoint(slot, &many, 7, 300);
    let live = store.live_count(slot);
    assert!(store.write().renew(&frozen, base).is_none(), "the merge gives up");
    assert_eq!(store.live_count(slot), live);
    let held = store.read().segments().map(|segment| segment.pending.changes.capacity()).sum::<usize>();
    assert_eq!(held, 0, "a list that is no use is not kept");
    assert!(store.save_in(&temp.0).expect("save").full);
    store.apply(slot, &log_steps()[0]);
    assert!(!store.save_in(&temp.0).expect("save").full);
    let loaded = load_in(&temp);
    assert_eq!((loaded.live_count(slot), loaded.volumes()[0].next_usn), (store.live_count(slot), 300));
}

/// A frame with a good checksum that holds something else after its changes.
#[test]
fn a_frame_that_is_not_all_changes_ends_the_log() {
    let (temp, store, slot, snapshot) = saved_store();
    store.apply_and_checkpoint(slot, &log_steps()[0], 7, 300);
    store.save_in(&temp.0).expect("save");
    let good = state(&store);
    let mut changes = Vec::new();
    log_steps()[1].iter().for_each(|change| log::put_change(&mut changes, change));
    for tail in [&[77u8, 1, 2][..], &[1], &[1, 0x80]] {
        let mut bytes = std::fs::read(log_path(&snapshot)).unwrap();
        let length = bytes.len();
        let changes = [&changes[..], tail].concat();
        log::Frame { volume: 0, journal_id: 7, next_usn: 400, changes: &changes }.put(&mut bytes);
        log::Frame { volume: 0, journal_id: 7, next_usn: 500, changes: &[] }.put(&mut bytes);
        std::fs::write(log_path(&snapshot), &bytes).unwrap();
        assert_eq!(state(&load_in(&temp)), good, "neither its cursor nor a part of its changes");
        std::fs::write(log_path(&snapshot), &bytes[..length]).unwrap();
    }
}

#[test]
fn a_forgotten_snapshot_is_not_loaded_and_the_next_full_save_is() {
    let (temp, store, slot, snapshot) = saved_store();
    forget_snapshot_in(&temp.0);
    assert!(!has_snapshot_in(&temp.0) && FileStore::load_fast_in(&temp.0).is_err());
    // A save of few changes does not bring the damaged file back.
    store.apply(slot, &log_steps()[0]);
    assert!(!store.save_in(&temp.0).expect("save").full);
    assert!(FileStore::load_fast_in(&temp.0).is_err());
    let (next, _) = store.save_and_map_in(&temp.0).expect("a full save");
    assert_ne!(next, snapshot);
    assert_eq!(state(&load_in(&temp)), state(&store));
}

#[test]
fn what_a_stop_left_of_the_pointer_file_is_deleted() {
    let (temp, store, _, _) = saved_store();
    let left = temp.0.join(format!("{SNAPSHOT_CURRENT_FILE}.4711.0.tmp"));
    let other = temp.0.join("file-index-exclusions.txt.4711.0.tmp");
    for path in [&left, &other] {
        std::fs::write(path, b"file-index.1-1.bin").unwrap();
    }
    drop(load_in(&temp));
    assert!(!left.exists() && other.exists(), "only our own files go");
    std::fs::write(&left, b"").unwrap();
    store.save_and_map_in(&temp.0).expect("a full save");
    assert!(!left.exists());
}

/// The order of the entries of one name: score, then place.
#[test]
fn the_entries_of_a_name_are_in_rank_order() {
    let (store, _) = store_with({
        let mut nodes = vec![dir(10, 5, "Windows"), dir(11, 5, "Work"), dir(12, 11, "deep"), dir(13, 12, "deeper")];
        for (at, parent) in [13, 10, 12, 11, 5].into_iter().enumerate() {
            nodes.push(file(100 + at as u64, parent, "same.txt"));
        }
        nodes.push(dir(200, 13, "same.txt"));
        nodes
    });
    let inner = store.read();
    let segment = inner.segments().next().unwrap();
    let name = segment.base.names.find("same.txt").expect("the name") as usize;
    let paths: Vec<String> = segment.entries_of(name).map(|entry| segment.path_of(entry)).collect();
    assert_eq!(paths[0], "C:\\Work\\deep\\deeper\\same.txt", "the folder bonus comes first");
    assert_eq!(paths[1..5], ["C:\\same.txt", "C:\\Work\\same.txt", "C:\\Work\\deep\\same.txt", "C:\\Work\\deep\\deeper\\same.txt"]);
    assert_eq!(paths[5], "C:\\Windows\\same.txt");
    let flags: Vec<u16> = segment.entries_of(name).map(|entry| segment.flags_of(entry as usize)).collect();
    assert!(flags[0] & FLAG_DIRECTORY != 0 && flags[5] & FLAG_PENALTY_MASK > flags[1] & FLAG_PENALTY_MASK);
}

/// One name in more forms than a byte can number, and a name that is too long.
#[test]
fn many_forms_of_one_name_round_trip() {
    let temp = TempDir::new();
    let form = |n: u64| -> String {
        "abcdefghijkl".chars().enumerate().map(|(at, c)| if n >> at & 1 != 0 { c.to_ascii_uppercase() } else { c }).collect()
    };
    let mut nodes = vec![dir(10, 5, "d")];
    nodes.extend((0..600).map(|n| file(100 + n, 10, &form(n))));
    nodes.push(file(5_000, 10, &"Ж".repeat(400)));
    nodes.push(file(5_001, 10, &"Ж".repeat(600)));
    nodes.push(file(5_002, 10, "Σίσυφος-ΣΑΣ.txt"));
    nodes.push(file(5_003, 10, "İstanbul ǅ.txt"));
    let (store, slot) = store_with(nodes);
    let mut wanted: Vec<String> = (0..600).map(|n| format!("C:\\d\\{}", form(n))).collect();
    wanted.extend(["C:\\d".into(), format!("C:\\d\\{}", "Ж".repeat(400))]);
    wanted.extend(["C:\\d\\Σίσυφος-ΣΑΣ.txt".into(), "C:\\d\\İstanbul ǅ.txt".into()]);
    wanted.sort();
    assert_eq!(all_paths(&store), wanted);
    assert_places_match_paths(&store);
    assert!(!store.apply(slot, &[upsert(file(5_004, 10, &"y".repeat(MAX_NAME_BYTES + 1)))]));
    store.save_in(&temp.0).expect("save");
    assert_eq!(all_paths(&load_in(&temp)), wanted);
    assert_eq!(find(&store, &"ΣΑΣ".to_lowercase()).len(), 0);
    assert_eq!(find(&store, "σίσυφος"), ["C:\\d\\Σίσυφος-ΣΑΣ.txt"]);
}

// ---------------------------------------------------------------------------
// Damaged files
// ---------------------------------------------------------------------------

/// Every read and change that the app does. The results do not matter.
fn use_everything(store: &FileStore, temp: &TempDir) {
    for query in ["readme", "reame", "plain", "docs", "a", "0123", "unmatched-typo-query"] {
        let tokens = [query];
        std::hint::black_box(store.candidates(&NameQuery::new(query, &tokens), 10, true, &|| false));
    }
    store.paths_below("c:\\");
    for slot in 0..2 {
        for record in [5, 10, 11, 20, 23, 100, 101, 4_000] {
            store.accepts_children(slot, record);
            store.folder_path(slot, record);
            store.apply(slot, &[
                upsert(file(record + 1, record, "Readme.md")),
                FsChange::Remove { record, seq: 1 },
                upsert(dir(record + 7_000, 5, "New")),
                upsert(dir(record, record + 7_000, "docs")),
            ]);
        }
    }
    let _ = store.save_and_map_in(&temp.0);
    store.paths_below("c:\\");
}

fn damaged_store_file(temp: &TempDir) -> Vec<u8> {
    let mut nodes = case_nodes();
    nodes.extend((0..900u64).map(|n| file(100 + n, 10 + n % 3, &format!("File-{:x}.txt", n.wrapping_mul(0x9e37_79b9_7f4a_7c15)))));
    nodes.push(excluded(4_000, 5, "node_modules"));
    let (store, _) = store_with(nodes);
    store.replace_volume(meta("vol-d", "D:\\"), sample());
    let path = temp.0.join("good.bin");
    store.save(&path).expect("save");
    std::fs::read(&path).unwrap()
}

/// Where the table of a file starts.
fn table_start(bytes: &[u8]) -> usize {
    u64::from_le_bytes(bytes[24..32].try_into().unwrap()) as usize
}

/// A damaged payload is found by the check in the background. Until then all
/// reads have to end, with any result.
#[test]
fn a_damaged_payload_never_panics_or_loops() {
    let temp = TempDir::new();
    let good = damaged_store_file(&temp);
    let payload = 40..table_start(&good);
    let mut random = Random(1);
    let mut found = 0;
    for round in 0..120u64 {
        let mut bytes = good.clone();
        match round % 4 {
            // Single bits.
            0 => (0..1 + round / 8).for_each(|_| {
                let at = payload.start as u64 + random.below(payload.len() as u64);
                bytes[at as usize] ^= 1 << random.below(8);
            }),
            // A part with random bytes, with ones, or from another place.
            kind => {
                let length = 1 + random.below(3_000) as usize;
                let from = payload.start + random.below((payload.len() - length) as u64) as usize;
                let other = payload.start + random.below((payload.len() - length) as u64) as usize;
                for at in 0..length {
                    bytes[from + at] = [random.below(256) as u8, 0xff, good[other + at]][kind as usize - 1];
                }
            }
        }
        let path = temp.0.join(format!("bad-{round}.bin"));
        std::fs::write(&path, &bytes).unwrap();
        let store = FileStore::load_fast(&path).expect("the payload is not read at load");
        use_everything(&store, &temp);
        drop(store);
        found += u64::from(FileStore::verify_snapshot(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }
    assert!(found >= 117, "only padding bytes may change without notice: {found}");
}

#[test]
fn a_damaged_header_or_table_or_a_short_file_does_not_load() {
    let temp = TempDir::new();
    let good = damaged_store_file(&temp);
    let bad = temp.0.join("bad.bin");
    let loads = |bytes: &[u8]| {
        std::fs::write(&bad, bytes).unwrap();
        FileStore::load_fast(&bad).is_ok()
    };
    assert!(loads(&good));
    // The id is only a name for the log, so it has no wrong value.
    for position in (0..16).chain(24..40).chain((table_start(&good)..good.len()).step_by(7)) {
        let mut bytes = good.clone();
        bytes[position] ^= 0x5a;
        assert!(!loads(&bytes), "byte {position} changed");
    }
    for length in (0..good.len()).step_by(997).chain(good.len() - 20..good.len()) {
        assert!(!loads(&good[..length]), "cut at {length}");
    }
    assert!(!loads(&[&good[..], &[0]].concat()), "a byte after the end");
    assert!(!loads(b"hello"));
    assert!(FileStore::load_fast(&temp.0.join("missing.bin")).is_err());
}

/// A wrong table with a good checksum: a load refuses it, or reads stay safe.
#[test]
fn a_wrong_table_with_a_good_checksum_never_panics() {
    let temp = TempDir::new();
    let good = damaged_store_file(&temp);
    let table = table_start(&good);
    let mut random = Random(3);
    let mut loaded = 0;
    for round in 0..240u64 {
        let mut bytes = good.clone();
        for _ in 0..1 + round % 3 {
            let at = table as u64 + random.below((good.len() - table) as u64);
            bytes[at as usize] = [0, 0xff, random.below(256) as u8][round as usize % 3];
        }
        let crc = crc32fast::hash(&bytes[table..]);
        bytes[36..40].copy_from_slice(&crc.to_le_bytes());
        let path = temp.0.join(format!("table-{round}.bin"));
        std::fs::write(&path, &bytes).unwrap();
        if let Ok(store) = FileStore::load_fast(&path) {
            loaded += 1;
            use_everything(&store, &temp);
            let _ = FileStore::verify_snapshot(&path);
        }
        let _ = std::fs::remove_file(&path);
    }
    assert!(loaded > 20, "the test has to get past the load: {loaded}");
}
