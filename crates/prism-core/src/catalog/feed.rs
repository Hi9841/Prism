//! Turns the records of one journal read into store changes.
//!
//! A record has no name, and to learn it costs an open of the file. So a file is
//! opened only when nothing else answers:
//! - a record whose parent folder the index does not look into gives nothing (or
//!   the removal of an entry that moved there): a build or an install in an
//!   excluded folder opens no file;
//! - many records of one file are one question (`fold`), and the create of an
//!   entry that the index has already (from a walk) is none;
//! - a new folder is walked, and the walk names everything in it;
//! - many new files in one folder are named by one listing of the folder.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::exclusions::{is_cache_tag, is_neighbor, Exclusions, Folder, CACHE_TAG_FILE};
use super::journal::{fold, Folded, JournalVolume, UsnRecord};
use super::store::{make_frn, split_frn, FileStore, FsChange, FsNode, RecordState, VolumeSlot};
use super::walk::FolderReader;

/// From this many files of one folder on, the folder is listed. A listing takes
/// the time of about three opens.
const LIST_FROM: usize = 4;
/// A listing stops after this many entries for each file that it has to name,
/// so a few new files in a huge folder do not cost a listing of all of it.
const LISTED_PER_FILE: usize = 64;
/// A hard link that comes in a closed folder can be the news of a link in an open
/// one: Cargo links the finished program from `deps` to its own folder. So many of
/// them are looked up in one read. A package manager makes thousands, all closed.
const LINK_LOOKUPS: usize = 32;
/// The links of one file that are looked at.
const LINKS_PER_FILE: usize = 64;

/// A volume of the index.
pub trait Index {
    /// What the index has for each record number.
    fn states(&self, records: &[u64]) -> Vec<RecordState>;
    /// The path of a folder that searches look into.
    fn folder_path(&self, record: u64) -> Option<String>;
}

impl Index for (&FileStore, VolumeSlot) {
    fn states(&self, records: &[u64]) -> Vec<RecordState> {
        self.0.record_states(self.1, records)
    }

    fn folder_path(&self, record: u64) -> Option<String> {
        self.0.folder_path(self.1, record)
    }
}

/// Where a file is now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Located {
    /// The full path, with no separator at the end.
    pub path: String,
    /// A junction, a symlink, or a mount point: a folder that is not entered.
    pub link: bool,
}

/// What the feed asks the disk. Each call opens a file, so the tests count them.
pub trait Disk {
    /// The place of a file by its id. `None`: it is gone, or there is no access.
    fn locate(&self, frn: u64, is_dir: bool) -> Option<Located>;
    /// The id of the folder at a path.
    fn folder_id(&self, path: &str) -> Option<u64>;
    fn exists(&self, path: &str) -> bool;
    fn is_cache_tag(&self, path: &str) -> bool;
    /// The paths of the hard links of a file, `limit` of them at most.
    fn links(&self, path: &str, limit: usize) -> Vec<String>;
    /// About `limit` entries of a folder.
    fn list(&self, path: &str, folder_record: u64, limit: usize) -> Vec<FsNode>;
    /// Appends a folder and everything below it (see `FolderReader::walk`).
    /// False when the walk was stopped.
    fn walk(&self, at: &Located, folder: &FsNode, rules: &Exclusions, nodes: &mut Vec<FsNode>) -> bool;
}

/// The disk of a volume with a journal.
pub struct VolumeDisk<'a> {
    pub journal: &'a JournalVolume,
    pub reader: RefCell<FolderReader>,
    pub cancel: &'a AtomicBool,
}

impl Disk for VolumeDisk<'_> {
    fn locate(&self, frn: u64, is_dir: bool) -> Option<Located> {
        self.journal.locate(frn, is_dir)
    }

    fn folder_id(&self, path: &str) -> Option<u64> {
        super::walk::folder_id(Path::new(path)).ok()
    }

    fn exists(&self, path: &str) -> bool {
        std::fs::symlink_metadata(path).is_ok()
    }

    fn is_cache_tag(&self, path: &str) -> bool {
        is_cache_tag(Path::new(path))
    }

    fn links(&self, path: &str, limit: usize) -> Vec<String> {
        self.journal.links(path, limit)
    }

    fn list(&self, path: &str, folder_record: u64, limit: usize) -> Vec<FsNode> {
        self.reader.borrow_mut().list(path, folder_record, limit)
    }

    fn walk(&self, at: &Located, folder: &FsNode, rules: &Exclusions, nodes: &mut Vec<FsNode>) -> bool {
        self.reader.borrow_mut().walk(&at.path, folder, rules, self.cancel, nodes)
    }
}

/// How a changed entry reaches the index.
enum Way {
    /// Its folder is in the index, and searches look into it.
    Open,
    /// It is in a folder that this read brings into the index.
    Entering,
    /// The index does not look into its folder.
    Closed,
}

/// The changes that the records of one read make. `None`: a walk was stopped,
/// and the records have to be read again.
pub fn changes_of(
    records: &[UsnRecord],
    index: &dyn Index,
    disk: &dyn Disk,
    rules: &Exclusions,
) -> Option<Vec<FsChange>> {
    let mut numbers: Vec<u64> = records
        .iter()
        .flat_map(|record| [split_frn(record.frn).0, split_frn(record.parent_frn).0])
        .collect();
    numbers.sort_unstable();
    numbers.dedup();
    let known = index.states(&numbers);
    let state = |record: u64| -> RecordState {
        numbers.binary_search(&record).ok().and_then(|at| known.get(at).copied()).unwrap_or_default()
    };
    let is_open = |frn: u64| {
        let (record, seq) = split_frn(frn);
        state(record).is_open_as(seq)
    };

    let mut actions = fold(records, &is_open);
    // Its name in the index is the one that it got, or a later one. A tag file
    // can have had no text yet when the index got it.
    actions.retain(|action| match *action {
        Folded::Resolve { frn, created: true, .. } => {
            let (record, seq) = split_frn(frn);
            state(record).seq != Some(seq) || state(record).cache_tag
        }
        _ => true,
    });
    // The folders that are not in the index yet (or were not looked into), and
    // the folder of each.
    let entering: HashMap<u64, u64> = actions
        .iter()
        .filter_map(|action| match action {
            Folded::Resolve { frn, parent_frn, is_dir: true, .. } if !is_open(*frn) => Some((*frn, *parent_frn)),
            _ => None,
        })
        .collect();
    let way_of = |parent: u64| -> Way {
        if is_open(parent) {
            return Way::Open;
        }
        let mut above = parent;
        // The limit ends a loop of broken records.
        for _ in 0..=entering.len() {
            match entering.get(&above) {
                Some(&next) if is_open(next) => return Way::Entering,
                Some(&next) => above = next,
                None => return Way::Closed,
            }
        }
        Way::Closed
    };

    let mut feed = Feed { index, disk, rules, changes: Vec::new() };
    let mut files: HashMap<u64, Vec<u64>> = HashMap::new();
    // Entries of the index that moved into an entering folder.
    let mut moved: Vec<(u64, u16)> = Vec::new();
    let mut link_lookups = LINK_LOOKUPS;
    for action in &actions {
        match *action {
            Folded::Remove { frn } => {
                let (record, seq) = split_frn(frn);
                if state(record).seq == Some(seq) {
                    feed.changes.push(FsChange::Remove { record, seq });
                }
            }
            Folded::Resolve { frn, parent_frn, is_dir, linked, .. } => {
                let (record, _) = split_frn(frn);
                let held = state(record).seq;
                match way_of(parent_frn) {
                    Way::Open if is_dir => {
                        if !feed.folder(frn, parent_frn, is_open(frn)) {
                            return None;
                        }
                    }
                    Way::Open if linked => feed.linked_file(frn, parent_frn, held),
                    Way::Open => files.entry(parent_frn).or_default().push(frn),
                    // The walk of the folder finds the link.
                    Way::Entering if linked => {}
                    Way::Closed if linked => {
                        if link_lookups > 0 {
                            link_lookups -= 1;
                            feed.linked_file(frn, parent_frn, held);
                        }
                    }
                    Way::Entering => moved.extend(held.map(|seq| (record, seq))),
                    Way::Closed => {
                        feed.changes.extend(held.map(|seq| FsChange::Remove { record, seq }));
                    }
                }
            }
        }
    }
    // The walks named what they found. The rest did not come into the index.
    if !moved.is_empty() {
        let found: HashSet<u64> = feed
            .changes
            .iter()
            .filter_map(|change| match change {
                FsChange::Upsert(node) => Some(node.record),
                FsChange::Remove { .. } => None,
            })
            .collect();
        let lost = moved.into_iter().filter(|(record, _)| !found.contains(record));
        feed.changes.extend(lost.map(|(record, seq)| FsChange::Remove { record, seq }));
    }
    for (parent_frn, frns) in files {
        feed.new_files(parent_frn, &frns);
    }
    Some(feed.changes)
}

struct Feed<'a> {
    index: &'a dyn Index,
    disk: &'a dyn Disk,
    rules: &'a Exclusions,
    changes: Vec<FsChange>,
}

fn split_path(path: &str) -> (&str, &str) {
    path.rsplit_once('\\').unwrap_or(("", path))
}

impl Feed<'_> {
    /// A new, renamed or moved folder in a folder of the index. Its contents
    /// come with it when the index does not have them (`has_contents`). False
    /// when a walk was stopped.
    fn folder(&mut self, frn: u64, parent_frn: u64, has_contents: bool) -> bool {
        let Some(at) = self.disk.locate(frn, true) else { return true };
        let node = self.node(frn, parent_frn, &at, true);
        let excluded = self.is_excluded(&at.path);
        if excluded || at.link || has_contents {
            self.entry_came(&at.path, parent_frn);
            self.changes.push(FsChange::Upsert(FsNode { excluded, ..node }));
            return true;
        }
        let mut nodes = Vec::new();
        if !self.disk.walk(&at, &node, self.rules, &mut nodes) {
            return false;
        }
        self.changes.extend(nodes.into_iter().map(FsChange::Upsert));
        self.entry_came(&at.path, parent_frn);
        true
    }

    /// New, renamed or moved files of one folder.
    fn new_files(&mut self, parent_frn: u64, frns: &[u64]) {
        let parent = split_frn(parent_frn).0;
        let folder = (frns.len() >= LIST_FROM).then(|| self.index.folder_path(parent)).flatten();
        let folder = folder.unwrap_or_default();
        let mut listed = HashMap::new();
        if !folder.is_empty() {
            let entries = self.disk.list(&folder, parent, frns.len() * LISTED_PER_FILE);
            listed.extend(entries.into_iter().map(|node| (make_frn(node.record, node.seq), node)));
        }
        for &frn in frns {
            if let Some(node) = listed.remove(&frn) {
                self.entry_came(&format!("{folder}\\{}", node.name), parent_frn);
                self.changes.push(FsChange::Upsert(node));
            } else if let Some(at) = self.disk.locate(frn, false) {
                self.file(frn, parent_frn, &at);
            }
        }
    }

    fn file(&mut self, frn: u64, parent_frn: u64, at: &Located) {
        self.entry_came(&at.path, parent_frn);
        self.changes.push(FsChange::Upsert(self.node(frn, parent_frn, at, false)));
    }

    /// A file that got or lost a hard link. The index has one entry for a file:
    /// with its name in the folder `parent_frn` if that is open, or else in any
    /// other folder that is.
    fn linked_file(&mut self, frn: u64, parent_frn: u64, held: Option<u16>) {
        let is_open = |frn: u64| {
            let (record, seq) = split_frn(frn);
            self.index.states(&[record]).first().is_some_and(|state| state.is_open_as(seq))
        };
        let (record, _) = split_frn(frn);
        let Some(at) = self.disk.locate(frn, false) else { return };
        let mut open = None;
        for path in self.disk.links(&at.path, LINKS_PER_FILE) {
            let folder_frn = self.disk.folder_id(split_path(&path).0);
            if let Some(folder_frn) = folder_frn.filter(|&folder| is_open(folder)) {
                let is_here = folder_frn == parent_frn;
                open = Some((folder_frn, path));
                if is_here {
                    break;
                }
            }
        }
        match open {
            Some((folder_frn, path)) => self.file(frn, folder_frn, &Located { path, link: false }),
            None => self.changes.extend(held.map(|seq| FsChange::Remove { record, seq })),
        }
    }

    fn node(&self, frn: u64, parent_frn: u64, at: &Located, is_dir: bool) -> FsNode {
        let (record, seq) = split_frn(frn);
        FsNode {
            record,
            seq,
            parent_record: split_frn(parent_frn).0,
            name: split_path(&at.path).1.to_string(),
            is_dir,
            excluded: false,
            link: at.link,
        }
    }

    fn is_excluded(&self, path: &str) -> bool {
        let lower = path.to_lowercase();
        let name = split_path(&lower).1;
        let parent = split_path(path).0;
        self.rules.has_rule_for(name)
            && self.rules.is_excluded(&Folder {
                path: &lower,
                name,
                has_neighbor: &|wanted| {
                    if !wanted.starts_with('*') {
                        return self.disk.exists(&format!("{parent}\\{wanted}"));
                    }
                    let record = self.disk.folder_id(parent).map_or(0, |frn| split_frn(frn).0);
                    let entries = self.disk.list(parent, record, LIST_FROM * LISTED_PER_FILE);
                    entries.iter().any(|entry| is_neighbor(wanted, &entry.name))
                },
            })
    }

    /// An entry came into the folder `parent_frn`, at `path`. It can be the sign
    /// that a rule waits for: then the folder itself, or a neighbor, goes out
    /// of the index.
    fn entry_came(&mut self, path: &str, parent_frn: u64) {
        let (folder, name) = split_path(path);
        let name = name.to_lowercase();
        if name == CACHE_TAG_FILE && folder.contains('\\') {
            let lower = folder.to_lowercase();
            let is_taken = self.rules.takes_tagged(&Folder {
                path: &lower,
                name: split_path(&lower).1,
                has_neighbor: &|_| false,
            });
            if is_taken && self.disk.is_cache_tag(path) {
                self.hide(folder, parent_frn);
            }
        }
        for beside in self.rules.folders_beside(&name) {
            let neighbor = format!("{folder}\\{beside}");
            if let Some(frn) = self.disk.folder_id(&neighbor) {
                // Its name with the case that it has on the disk.
                let at = self.disk.locate(frn, true).filter(|at| self.is_excluded(&at.path));
                if let Some(at) = at {
                    let node = self.node(frn, parent_frn, &at, true);
                    self.changes.push(FsChange::Upsert(FsNode { excluded: true, ..node }));
                }
            }
        }
    }

    fn hide(&mut self, path: &str, frn: u64) {
        let Some(parent_frn) = self.disk.folder_id(split_path(path).0) else { return };
        let at = Located { path: path.to_string(), link: false };
        let node = self.node(frn, parent_frn, &at, true);
        self.changes.push(FsChange::Upsert(FsNode { excluded: true, ..node }));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;

    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    use windows::Win32::System::Ioctl::{
        USN_REASON_CLOSE, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE, USN_REASON_HARD_LINK_CHANGE,
        USN_REASON_RENAME_NEW_NAME,
    };

    use super::super::store::{FileStore, VolumeBackend, VolumeMeta, VolumeSlot};
    use super::*;

    const CREATE: u32 = USN_REASON_FILE_CREATE;
    const DELETE: u32 = USN_REASON_FILE_DELETE | USN_REASON_CLOSE;
    const RENAME: u32 = USN_REASON_RENAME_NEW_NAME;
    const LINK: u32 = USN_REASON_HARD_LINK_CHANGE;
    /// The root folder of an NTFS volume.
    const ROOT: u64 = 0x0005_0000_0000_0005;

    /// The id of the test file number `n`.
    fn id(n: u64) -> u64 {
        make_frn(n, 1)
    }

    struct Entry {
        path: String,
        is_dir: bool,
        link: bool,
    }

    /// A volume in memory that counts what it is asked.
    #[derive(Default)]
    struct FakeDisk {
        entries: BTreeMap<u64, Entry>,
        /// More paths of a file: its other hard links.
        links: Vec<(u64, String)>,
        tags: Vec<String>,
        stopped: bool,
        located: Cell<usize>,
        listed: Cell<usize>,
        walked: Cell<usize>,
        looked: Cell<usize>,
    }

    impl FakeDisk {
        fn add(&mut self, frn: u64, path: &str, is_dir: bool) {
            self.entries.insert(frn, Entry { path: format!("C:\\{path}"), is_dir, link: false });
        }

        fn frn_of(&self, path: &str) -> Option<u64> {
            if path.eq_ignore_ascii_case("C:") {
                return Some(ROOT);
            }
            self.entries.iter().find(|(_, entry)| entry.path.eq_ignore_ascii_case(path)).map(|(&frn, _)| frn)
        }

        fn node(&self, frn: u64, entry: &Entry) -> FsNode {
            let (folder, name) = split_path(&entry.path);
            let (record, seq) = split_frn(frn);
            FsNode {
                record,
                seq,
                parent_record: split_frn(self.frn_of(folder).unwrap()).0,
                name: name.into(),
                is_dir: entry.is_dir,
                excluded: false,
                link: entry.link,
            }
        }

        /// Every open of a file that the feed caused.
        fn opens(&self) -> usize {
            self.located.get() + self.listed.get() + self.walked.get() + self.looked.get()
        }
    }

    fn count(counter: &Cell<usize>) {
        counter.set(counter.get() + 1);
    }

    impl Disk for FakeDisk {
        fn locate(&self, frn: u64, _: bool) -> Option<Located> {
            count(&self.located);
            self.entries.get(&frn).map(|entry| Located { path: entry.path.clone(), link: entry.link })
        }

        fn folder_id(&self, path: &str) -> Option<u64> {
            count(&self.looked);
            self.frn_of(path)
        }

        fn exists(&self, path: &str) -> bool {
            count(&self.looked);
            self.frn_of(path).is_some()
        }

        fn is_cache_tag(&self, path: &str) -> bool {
            count(&self.looked);
            self.tags.iter().any(|tag| tag == path)
        }

        fn links(&self, path: &str, _: usize) -> Vec<String> {
            count(&self.looked);
            let frn = self.frn_of(path).unwrap();
            let others = self.links.iter().filter(|(of, _)| *of == frn).map(|(_, path)| path.clone());
            std::iter::once(path.to_string()).chain(others).collect()
        }

        fn list(&self, path: &str, folder_record: u64, _: usize) -> Vec<FsNode> {
            count(&self.listed);
            assert_eq!(self.frn_of(path).map(|frn| split_frn(frn).0), Some(folder_record));
            let inside = self.entries.iter().filter(|(_, entry)| split_path(&entry.path).0 == path);
            inside.map(|(&frn, entry)| self.node(frn, entry)).collect()
        }

        fn walk(&self, at: &Located, folder: &FsNode, _: &Exclusions, nodes: &mut Vec<FsNode>) -> bool {
            count(&self.walked);
            let below = format!("{}\\", at.path);
            nodes.push(folder.clone());
            let mut found: Vec<_> =
                self.entries.iter().filter(|(_, entry)| entry.path.starts_with(&below)).collect();
            found.sort_by_key(|(_, entry)| entry.path.clone());
            nodes.extend(found.into_iter().map(|(&frn, entry)| self.node(frn, entry)));
            !self.stopped
        }
    }

    /// A store with the folders `work` (10), `work\old` (11), and the excluded
    /// `work\node_modules` (12), and the file `work\a.txt` (13).
    struct Fixture {
        store: FileStore,
        slot: VolumeSlot,
        rules: Exclusions,
    }

    impl Fixture {
        fn new() -> Self {
            let store = FileStore::new();
            let meta = VolumeMeta {
                volume_id: "vol".into(),
                mount_path: "C:\\".into(),
                root_record: 5,
                backend: VolumeBackend::Journal,
                journal_id: 1,
                next_usn: 1,
                exclusions: 0,
            };
            let node = |record, parent_record, name: &str, is_dir, excluded| FsNode {
                record,
                seq: 1,
                parent_record,
                name: name.into(),
                is_dir,
                excluded,
                link: false,
            };
            let slot = store.replace_volume(
                meta,
                [
                    node(10, 5, "work", true, false),
                    node(11, 10, "old", true, false),
                    node(12, 10, "node_modules", true, true),
                    node(13, 10, "a.txt", false, false),
                ],
            );
            let rules = Exclusions::with_home(
                &["node_modules", "<cachedir.tag>", "target <beside> cargo.toml", "obj <beside> *.csproj"],
                None,
            );
            Self { store, slot, rules }
        }

        fn disk() -> FakeDisk {
            let mut disk = FakeDisk::default();
            disk.add(id(10), "work", true);
            disk.add(id(11), r"work\old", true);
            disk.add(id(12), r"work\node_modules", true);
            disk.add(id(13), r"work\a.txt", false);
            disk
        }

        fn changes(&self, disk: &FakeDisk, records: &[UsnRecord]) -> Vec<FsChange> {
            changes_of(records, &(&self.store, self.slot), disk, &self.rules).expect("not stopped")
        }

        /// Reads the records and applies them. Gives the paths in the index.
        fn feed(&self, disk: &FakeDisk, records: &[UsnRecord]) -> Vec<String> {
            self.store.apply(self.slot, &self.changes(disk, records));
            let mut paths: Vec<String> =
                self.store.paths_below("c:\\").into_iter().map(|(path, _)| path[3..].to_string()).collect();
            paths.sort();
            paths
        }
    }

    fn record(frn: u64, parent_frn: u64, reason: u32, is_dir: bool) -> UsnRecord {
        let attributes = if is_dir { FILE_ATTRIBUTE_DIRECTORY.0 } else { 0x20 };
        UsnRecord { frn, parent_frn, usn: 0, reason, attributes }
    }

    #[test]
    fn a_build_in_an_excluded_folder_asks_the_disk_nothing() {
        let (index, disk) = (Fixture::new(), Fixture::disk());
        // 200 folders and 10,000 files, made, renamed, linked and removed.
        let mut records = Vec::new();
        for folder in 0..200 {
            records.push(record(id(1_000 + folder), id(12), CREATE, true));
            for file in 0..50 {
                let frn = id(10_000 + folder * 50 + file);
                records.push(record(frn, id(1_000 + folder), CREATE, false));
                records.push(record(frn, id(12), RENAME, false));
                records.push(record(frn, id(1_000 + folder), LINK, false));
                records.push(record(frn, id(1_000 + folder), DELETE, false));
            }
        }
        assert_eq!(index.changes(&disk, &records), vec![]);
        assert_eq!(disk.opens(), 0, "{} records", records.len());
    }

    #[test]
    fn a_new_excluded_folder_costs_the_questions_about_itself_only() {
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        disk.add(id(20), r"work\cargo.toml", false);
        index.feed(&disk, &[record(id(20), id(10), CREATE, false)]);
        disk.add(id(21), r"work\target", true);
        let mut records = vec![record(id(21), id(10), CREATE, true)];
        for file in 0..5_000 {
            disk.add(id(1_000 + file), &format!(r"work\target\{file}.o"), false);
            records.push(record(id(1_000 + file), id(21), CREATE, false));
        }
        let before = disk.opens();
        let paths = index.feed(&disk, &records);
        assert!(!paths.iter().any(|path| path.contains(".o")));
        assert!(!index.store.accepts_children(index.slot, 21));
        // Where is it, and is the neighbor of its rule there?
        assert_eq!(disk.opens() - before, 2);
        // The rest of the build asks nothing.
        let more: Vec<_> = (6_000..7_000).map(|n| record(id(n), id(21), CREATE, false)).collect();
        assert_eq!(index.changes(&disk, &more), vec![]);
        assert_eq!(disk.opens() - before, 2);
    }

    #[test]
    fn a_new_folder_is_walked_once_and_its_files_are_not_opened() {
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        disk.add(id(20), r"work\repo", true);
        disk.add(id(21), r"work\repo\src", true);
        let mut records = vec![record(id(20), id(10), CREATE, true), record(id(21), id(20), CREATE, true)];
        for file in 0..1_000 {
            disk.add(id(1_000 + file), &format!(r"work\repo\src\{file}.rs"), false);
            records.push(record(id(1_000 + file), id(21), CREATE, false));
        }
        let paths = index.feed(&disk, &records);
        assert_eq!(paths.iter().filter(|path| path.ends_with(".rs")).count(), 1_000);
        assert_eq!((disk.located.get(), disk.walked.get(), disk.opens()), (1, 1, 2));
        // The walk was faster than the journal: the records come in later reads.
        assert_eq!(index.changes(&disk, &records[500..]), vec![]);
        assert_eq!(disk.opens(), 2);
        // A new name is news, also for a file with a create in the same read.
        disk.add(id(1_000), r"work\repo\src\other.rs", false);
        let renamed = [record(id(1_000), id(21), CREATE, false), record(id(1_000), id(21), RENAME, false)];
        assert!(index.feed(&disk, &renamed).contains(&r"work\repo\src\other.rs".into()));
    }

    #[test]
    fn many_new_files_of_one_folder_are_named_by_one_listing() {
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        let mut records = Vec::new();
        for file in 0..500 {
            disk.add(id(1_000 + file), &format!(r"work\old\{file}.jpg"), false);
            // Three records of each file, as a download makes them.
            for reason in [CREATE, RENAME, RENAME | USN_REASON_CLOSE] {
                records.push(record(id(1_000 + file), id(11), reason, false));
            }
        }
        let paths = index.feed(&disk, &records);
        assert_eq!(paths.iter().filter(|path| path.ends_with(".jpg")).count(), 500);
        assert_eq!((disk.listed.get(), disk.opens()), (1, 1));
        // A few files are opened: no listing of what can be a huge folder.
        disk.add(id(20), r"work\old\b.txt", false);
        assert!(index.feed(&disk, &[record(id(20), id(11), CREATE, false)]).contains(&r"work\old\b.txt".into()));
        assert_eq!((disk.located.get(), disk.listed.get()), (1, 1));
    }

    #[test]
    fn a_remove_is_a_change_only_for_an_entry_of_the_index() {
        let (index, disk) = (Fixture::new(), Fixture::disk());
        assert_eq!(index.changes(&disk, &[record(id(99), id(10), DELETE, false)]), vec![]);
        assert_eq!(index.changes(&disk, &[record(make_frn(13, 7), id(10), DELETE, false)]), vec![]);
        let remove = |record| FsChange::Remove { record, seq: 1 };
        assert_eq!(index.changes(&disk, &[record(id(13), id(10), DELETE, false)]), vec![remove(13)]);
        // Moved to an excluded folder, or to one that the index does not know.
        for folder in [id(12), id(77)] {
            assert_eq!(index.changes(&disk, &[record(id(13), folder, RENAME, false)]), vec![remove(13)]);
            assert_eq!(index.changes(&disk, &[record(id(11), folder, RENAME, true)]), vec![remove(11)]);
        }
        assert_eq!(disk.opens(), 0);
    }

    #[test]
    fn a_folder_comes_in_with_its_contents_and_a_renamed_one_is_not_walked() {
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        // From the recycle bin: only the folder has a record.
        disk.add(id(20), r"work\back", true);
        disk.add(id(21), r"work\back\kept.txt", false);
        let paths = index.feed(&disk, &[record(id(20), id(10), RENAME, true)]);
        assert!(paths.contains(&r"work\back\kept.txt".into()));
        assert_eq!(disk.walked.get(), 1);
        disk.add(id(20), r"work\again", true);
        disk.add(id(21), r"work\again\kept.txt", false);
        let paths = index.feed(&disk, &[record(id(20), id(10), RENAME, true)]);
        assert!(paths.contains(&r"work\again\kept.txt".into()));
        assert_eq!(disk.walked.get(), 1);
        // Renamed to an excluded name, and back.
        disk.add(id(20), r"work\obj\node_modules", true);
        disk.entries.get_mut(&id(20)).unwrap().path = r"C:\work\node_modules".into();
        assert!(!index.feed(&disk, &[record(id(20), id(10), RENAME, true)]).iter().any(|path| path.contains("kept")));
        disk.add(id(20), r"work\again", true);
        assert!(index.feed(&disk, &[record(id(20), id(10), RENAME, true)]).contains(&r"work\again\kept.txt".into()));
        assert_eq!(disk.walked.get(), 2);
        // A junction is not entered.
        disk.add(id(30), r"work\link", true);
        disk.entries.get_mut(&id(30)).unwrap().link = true;
        index.feed(&disk, &[record(id(30), id(10), CREATE, true)]);
        assert_eq!(disk.walked.get(), 2);
    }

    #[test]
    fn a_record_that_is_used_again_is_a_new_folder() {
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        disk.entries.remove(&id(11));
        let reused = make_frn(11, 2);
        disk.add(reused, r"work\new", true);
        disk.add(id(21), r"work\new\inside.txt", false);
        let records = [record(id(11), id(10), DELETE, true), record(reused, id(10), CREATE, true)];
        let paths = index.feed(&disk, &records);
        assert!(paths.contains(&r"work\new\inside.txt".into()) && !paths.contains(&r"work\old".into()));
    }

    #[test]
    fn an_entry_that_moves_into_a_new_folder_keeps_one_place() {
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        disk.add(id(20), r"work\sorted", true);
        disk.add(id(13), r"work\sorted\a.txt", false);
        let records = [record(id(20), id(10), CREATE, true), record(id(13), id(20), RENAME, false)];
        let paths = index.feed(&disk, &records);
        assert!(paths.contains(&r"work\sorted\a.txt".into()) && !paths.contains(&r"work\a.txt".into()));
        // The new folder is an excluded one: the entry goes.
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        disk.entries.remove(&id(12));
        disk.add(id(20), r"work\old\node_modules", true);
        disk.add(id(13), r"work\old\node_modules\a.txt", false);
        let records = [record(id(20), id(11), CREATE, true), record(id(13), id(20), RENAME, false)];
        assert!(!index.feed(&disk, &records).iter().any(|path| path.ends_with("a.txt")));
    }

    #[test]
    fn a_sign_that_comes_late_takes_the_folder_out() {
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        disk.add(id(20), r"work\old\kept.o", false);
        index.feed(&disk, &[record(id(20), id(11), CREATE, false)]);
        // A file with the name of a tag, and no signature.
        disk.add(id(21), r"work\old\CACHEDIR.TAG", false);
        let tag = [record(id(21), id(11), CREATE, false)];
        assert!(index.feed(&disk, &tag).contains(&r"work\old\kept.o".into()));
        disk.tags.push(r"C:\work\old\CACHEDIR.TAG".into());
        let paths = index.feed(&disk, &tag);
        assert!(!paths.iter().any(|path| path.starts_with(r"work\old")), "{paths:?}");
        assert!(index.feed(&disk, &[]).contains(&"work".into()));

        // The folder of a neighbor rule is there before the neighbor.
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        disk.add(id(30), r"work\Obj", true);
        disk.add(id(31), r"work\Obj\x.dll", false);
        assert!(index.feed(&disk, &[record(id(30), id(10), CREATE, true)]).contains(&r"work\Obj\x.dll".into()));
        disk.add(id(32), r"work\App.csproj", false);
        let changes = index.changes(&disk, &[record(id(32), id(10), CREATE, false)]);
        assert!(changes.iter().any(|change| matches!(change, FsChange::Upsert(node) if node.excluded && node.name == "Obj")));
        assert!(!index.feed(&disk, &[record(id(32), id(10), CREATE, false)]).contains(&r"work\Obj\x.dll".into()));
    }

    #[test]
    fn a_link_in_an_excluded_folder_leaves_the_entry_alone() {
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        // A package store links a file of the index.
        disk.links.push((id(13), r"C:\work\node_modules\a.txt".into()));
        let before = index.feed(&disk, &[]);
        assert_eq!(index.feed(&disk, &[record(id(13), id(12), LINK, false)]), before);
        // An install makes thousands of links in the excluded folder.
        let mut records = Vec::new();
        for file in 0..5_000 {
            disk.add(id(10_000 + file), &format!(r"work\node_modules\{file}.js"), false);
            records.push(record(id(10_000 + file), id(12), LINK, false));
        }
        let opens = disk.opens();
        assert_eq!(index.changes(&disk, &records), vec![]);
        assert_eq!(disk.opens() - opens, LINK_LOOKUPS * 3, "a few are looked up, not all");
        // The link in the index goes, another one stays outside of it.
        disk.links.clear();
        disk.add(id(13), r"work\node_modules\a.txt", false);
        let gone = index.changes(&disk, &[record(id(13), id(10), LINK, false)]);
        assert_eq!(gone, vec![FsChange::Remove { record: 13, seq: 1 }]);
        // A link in an open folder is a new name for the entry.
        disk.add(id(13), r"work\old\b.txt", false);
        let paths = index.feed(&disk, &[record(id(13), id(11), LINK, false)]);
        assert!(paths.contains(&r"work\old\b.txt".into()) && !paths.contains(&r"work\a.txt".into()));
    }

    #[test]
    fn a_cargo_build_brings_the_program_and_not_its_parts() {
        // The journal can name a new link by its own folder, or by the folder of
        // the first link. The program has to come in both cases.
        for link_folder in [id(21), id(24)] {
            let (mut index, mut disk) = (Fixture::new(), Fixture::disk());
            index.rules = Exclusions::default_list(Path::new(r"C:\data"));
            for (frn, path, is_dir) in [
                (20, r"work\target", true),
                (21, r"work\target\debug", true),
                (22, r"work\target\debug\.cargo-lock", false),
                (23, r"work\target\debug\.fingerprint", true),
                (24, r"work\target\debug\deps", true),
                (25, r"work\target\debug\build", true),
                (26, r"work\target\debug\incremental", true),
            ] {
                disk.add(id(frn), path, is_dir);
            }
            let folders = [(20, 10), (21, 20), (23, 21), (24, 21), (25, 21), (26, 21)];
            let mut records = vec![record(id(22), id(21), CREATE, false)];
            records.extend(folders.map(|(folder, parent)| record(id(folder), id(parent), CREATE, true)));
            // The fake walk applies no rules: the folders have to go by their own records.
            index.feed(&disk, &records);
            let renames = folders[2..].iter().map(|&(folder, parent)| record(id(folder), id(parent), RENAME, true));
            index.feed(&disk, &renames.collect::<Vec<_>>());

            let mut records = Vec::new();
            for part in 0..4_000 {
                let folder = [23, 24, 25, 26][part as usize % 4];
                disk.add(id(10_000 + part), &format!(r"work\target\debug\deps\{part}.o"), false);
                records.push(record(id(10_000 + part), id(folder), CREATE, false));
            }
            disk.add(id(30), r"work\target\debug\deps\app-1a2b.exe", false);
            disk.links.push((id(30), r"C:\work\target\debug\app.exe".into()));
            records.push(record(id(30), id(24), CREATE, false));
            records.push(record(id(30), link_folder, LINK | USN_REASON_CLOSE, false));
            let opens = disk.opens();
            let paths = index.feed(&disk, &records);
            assert!(paths.contains(&r"work\target\debug\app.exe".into()), "{paths:?}");
            assert!(!paths.iter().any(|path| path.contains(r"\deps\") || path.ends_with(".o")));
            assert!(disk.opens() - opens <= 5, "{} opens for {} records", disk.opens() - opens, records.len());
        }
    }

    #[test]
    fn a_stopped_walk_gives_no_changes() {
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        disk.add(id(20), r"work\repo", true);
        disk.stopped = true;
        let records = [record(id(20), id(10), CREATE, true)];
        assert_eq!(changes_of(&records, &(&index.store, index.slot), &disk, &index.rules), None);
    }

    #[test]
    fn the_root_of_the_volume_is_a_folder_like_others() {
        let (index, mut disk) = (Fixture::new(), Fixture::disk());
        disk.add(id(20), "top.txt", false);
        assert!(index.feed(&disk, &[record(id(20), ROOT, CREATE, false)]).contains(&"top.txt".into()));
        // A tag in the root does not take out the volume.
        disk.add(id(21), "CACHEDIR.TAG", false);
        disk.tags.push(r"C:\CACHEDIR.TAG".into());
        assert!(index.feed(&disk, &[record(id(21), ROOT, CREATE, false)]).contains(&"top.txt".into()));
    }
}
