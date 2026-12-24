//! What the thread of a volume asks the store to keep it current: what is known
//! of the records in a journal batch, and which folders a changed exclusion
//! list hides or shows.

use std::collections::{HashMap, HashSet};

use super::{FileStore, FsNode, Segment, VolumeSlot, FLAG_DEAD, FLAG_DIRECTORY, FLAG_EXCLUDED, NONE, ROOT_ENTRY};
use crate::catalog::exclusions::{is_neighbor, Exclusions, Folder, CACHE_TAG_FILE};

/// What the index holds for a file record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecordState {
    /// The sequence number of its entry, if it has one that can be removed.
    pub seq: Option<u16>,
    /// It is a folder that searches look into: its new entries come into the index.
    pub open: bool,
    /// It has the name of a cache tag file.
    pub cache_tag: bool,
}

impl RecordState {
    /// Whether the folder with this sequence number is open. A record that is
    /// used again is another folder. The volume root has no `seq` here: its
    /// record is never used again.
    pub fn is_open_as(&self, seq: u16) -> bool {
        self.open && self.seq.is_none_or(|held| held == seq)
    }
}

/// A folder and its full path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderAt {
    pub node: FsNode,
    pub path: String,
}

/// What a new exclusion list changes. The caller checks on the disk what the
/// index cannot know: is a tag file a real one, and does a folder with no
/// known contents hold one?
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ListChange {
    /// A rule takes these now. `excluded` is set.
    pub hide: Vec<FsNode>,
    /// These hold a file named like a cache tag, and the list takes caches.
    pub tagged: Vec<FolderAt>,
    /// No rule takes these any more. `excluded` is not set.
    pub show: Vec<FolderAt>,
}

impl FileStore {
    /// The state of each record, in the order asked, under one lock.
    pub fn record_states(&self, slot: VolumeSlot, records: &[u64]) -> Vec<RecordState> {
        let inner = self.read();
        let Some(segment) = inner.segment(slot) else {
            return vec![RecordState::default(); records.len()];
        };
        let state = |&record: &u64| {
            let Some(entry) = segment.entry_of(record) else { return RecordState::default() };
            let live = segment.flags_of(entry as usize) & FLAG_DEAD == 0;
            RecordState {
                seq: (live && entry != ROOT_ENTRY).then(|| segment.seq_of(entry as usize)),
                open: live && segment.accepts(entry),
                cache_tag: segment.display_name(entry as usize).eq_ignore_ascii_case(CACHE_TAG_FILE),
            }
        };
        records.iter().map(state).collect()
    }

    /// Compares the folders of a volume with a new exclusion list. The names in
    /// the index answer nearly everything, so no walk is needed.
    pub fn compare_exclusions(&self, slot: VolumeSlot, rules: &Exclusions) -> ListChange {
        self.read().segment(slot).map_or_else(ListChange::default, |segment| segment.compare_exclusions(rules))
    }

    /// Drops everything below excluded folders from memory, and marks the volume
    /// as up to date with the list of this fingerprint.
    pub fn finish_exclusions(&self, slot: VolumeSlot, fingerprint: u64) {
        self.compact_slot(slot);
        if let Some(segment) = self.write().segment_mut(slot) {
            segment.meta.exclusions = fingerprint;
            self.bump_mutation();
        }
        self.dirty.store(true, super::AtomicOrdering::Release);
    }
}

impl Segment {
    /// The visible entries with this lowercase name.
    fn entries_named<'a>(&'a self, lower: &str) -> impl Iterator<Item = u32> + 'a {
        let name = self.base.find_name(lower).or_else(|| self.delta.names_map.get(lower).copied());
        let mut next = name.map_or(NONE, |name| self.name_head(name as usize));
        let mut left = self.entries();
        std::iter::from_fn(move || {
            while next != NONE && left > 0 {
                left -= 1;
                let entry = next;
                next = self.next_of(entry as usize);
                if self.flags_of(entry as usize) & FLAG_DEAD == 0 && self.parent_alive(entry as usize) {
                    return Some(entry);
                }
            }
            None
        })
    }

    /// The folders that have an entry like `wanted` (see `is_neighbor`).
    fn folders_with(&self, wanted: &str) -> HashSet<u32> {
        let parents = |name: &str| {
            self.entries_named(name).map(|entry| self.parent_of(entry as usize)).collect::<Vec<_>>()
        };
        if !wanted.starts_with('*') {
            return parents(wanted).into_iter().collect();
        }
        (0..self.name_count())
            .map(|name| self.name_str(name))
            .filter(|name| is_neighbor(wanted, name))
            .flat_map(parents)
            .collect()
    }

    fn compare_exclusions(&self, rules: &Exclusions) -> ListChange {
        let mut record_of = vec![NONE; self.entries()];
        let (keys, vals) = self.merged_records();
        for (record, entry) in keys.into_iter().zip(vals) {
            if let Some(held) = record_of.get_mut(entry as usize) {
                *held = record;
            }
        }
        record_of[ROOT_ENTRY as usize] = self.meta.root_record as u32;
        let node = |entry: u32, excluded: bool| FsNode {
            record: u64::from(record_of[entry as usize]),
            seq: self.seq_of(entry as usize),
            parent_record: u64::from(record_of[self.parent_of(entry as usize) as usize]),
            name: self.display_name(entry as usize).to_string(),
            is_dir: true,
            excluded,
            link: false,
        };
        let known = |entry: u32| {
            entry != ROOT_ENTRY
                && record_of[entry as usize] != NONE
                && self.flags_of(entry as usize) & FLAG_DIRECTORY != 0
        };
        let is_hidden = |entry: u32| self.flags_of(entry as usize) & FLAG_EXCLUDED != 0;

        let mut neighbors: HashMap<String, HashSet<u32>> = HashMap::new();
        let mut asks = |entry: u32, question: &dyn Fn(&Folder<'_>) -> bool| {
            let path = self.path_of(entry).to_lowercase();
            let parent = self.parent_of(entry as usize);
            let cache = std::cell::RefCell::new(&mut neighbors);
            question(&Folder {
                path: &path,
                name: path.rsplit('\\').next().unwrap_or(&path),
                has_neighbor: &|wanted| {
                    let mut cache = cache.borrow_mut();
                    if !cache.contains_key(wanted) {
                        let folders = self.folders_with(wanted);
                        cache.insert(wanted.to_string(), folders);
                    }
                    cache[wanted].contains(&parent)
                },
            })
        };

        let mut change = ListChange::default();
        let names: HashSet<&str> = rules.folder_names().collect();
        for name in names {
            for entry in self.entries_named(name) {
                if known(entry) && !is_hidden(entry) && asks(entry, &|folder| rules.is_excluded(folder)) {
                    change.hide.push(node(entry, true));
                }
            }
        }
        for tag in self.entries_named(CACHE_TAG_FILE) {
            let entry = self.parent_of(tag as usize);
            if known(entry) && asks(entry, &|folder| rules.takes_tagged(folder)) {
                change.tagged.push(FolderAt { node: node(entry, true), path: self.path_of(entry) });
            }
        }
        for entry in 1..self.entries() as u32 {
            if self.flags_of(entry as usize) & (FLAG_EXCLUDED | FLAG_DEAD) == FLAG_EXCLUDED
                && known(entry)
                && self.parent_alive(entry as usize)
                && !asks(entry, &|folder| rules.is_excluded(folder))
            {
                change.show.push(FolderAt { node: node(entry, false), path: self.path_of(entry) });
            }
        }
        change
    }
}
