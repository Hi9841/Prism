//! The entries of one volume: an immutable `Base` with a `Delta` on top.
//!
//! Every read takes the overlay into account. A base entry that changed keeps
//! its number, so its children still find their parent.

use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;

use super::base::{build_base, Base, Source, Texts};
use super::delta::{Delta, Entry, IdMap, AS_BASE, LOWERCASE};
use super::filter::NameFilter;
use super::log;
use super::names::{by_len, NameReader, Symbols};
use super::{
    lowercase, FsChange, FsNode, VolumeMeta, VolumeSlot, FLAG_DEAD, FLAG_DIRECTORY, FLAG_EXCLUDED,
    FLAG_PENALTY_MASK, FLAG_ROOT, MAX_DEPTH, MAX_RECORD, NONE, PENALTY_STEP,
};
use crate::catalog::search::{file_name_penalty, path_depth, path_penalty};

/// Folders whose location penalty the overlay remembers.
const MAX_BELOW: usize = 4_096;

pub(super) struct Segment {
    pub(super) id: u64,
    pub(super) slot: VolumeSlot,
    pub(super) meta: VolumeMeta,
    root_path: String,
    root_places: u32,
    pub(super) base: Arc<Base>,
    pub(super) delta: Delta,
    /// Dead entries. A new base has none.
    deleted: usize,
    /// Every entry has live folders above it.
    pub(super) all_ancestors_live: bool,
    /// Entries that a search met below a dead folder.
    pub(super) hidden_seen: AtomicUsize,
    /// A folder has a new path: the penalties of the entries below it are old.
    moved_folder: bool,
    pub(super) pending: Pending,
}

/// Bytes that each list of `Pending` can have: about 180,000 changes.
const MAX_PENDING: usize = super::persist::MAX_LOG_BYTES as usize;

/// The changes that no file holds yet, as log text.
#[derive(Default)]
pub(super) struct Pending {
    /// `changes` has everything since the last save. If not, the next save
    /// writes a new snapshot.
    pub(super) on: bool,
    pub(super) changes: Vec<u8>,
    /// The journal id and cursor of the last save.
    pub(super) saved: (u64, i64),
    /// Every change since `FileStore::freeze`, for `Inner::renew`. Also those
    /// that changed nothing here: the new base does not have the entries that
    /// are hidden here, so there the same change can have an effect.
    pub(super) since_freeze: Option<Vec<u8>>,
}

impl Pending {
    fn keep(&mut self, change: &FsChange, changed: bool) {
        if let Some(changes) = &mut self.since_freeze {
            log::put_change(changes, change);
            if changes.len() > MAX_PENDING {
                // `renew` gives up, and the next save starts again.
                self.since_freeze = None;
            }
        }
        if changed && self.on {
            log::put_change(&mut self.changes, change);
            if self.changes.len() > MAX_PENDING {
                (self.on, self.changes) = (false, Vec::new());
            }
        }
    }
}

fn root_places_of(root_path: &str) -> u32 {
    let depth = path_depth(root_path).min(0xffff) as u32;
    let length = root_path.len().min(0xffff) as u32;
    depth << 16 | length
}

impl Segment {
    pub(super) fn new(id: u64, meta: VolumeMeta, base: Arc<Base>) -> Self {
        let root_path = meta.mount_path.trim_end_matches('\\').to_string();
        Self {
            id,
            slot: 0,
            root_places: root_places_of(&root_path),
            root_path,
            meta,
            base,
            delta: Delta::default(),
            deleted: 0,
            all_ancestors_live: true,
            hidden_seen: AtomicUsize::new(0),
            moved_folder: false,
            pending: Pending::default(),
        }
    }

    /// The segment as it is now, to read without a lock. The base is shared.
    pub(super) fn frozen(&self) -> Self {
        Self {
            slot: self.slot,
            delta: self.delta.clone(),
            deleted: self.deleted,
            all_ancestors_live: self.all_ancestors_live,
            moved_folder: self.moved_folder,
            ..Self::new(self.id, self.meta.clone(), Arc::clone(&self.base))
        }
    }

    /// A base of the live entries. The same base when nothing changed. Fails
    /// when the base is damaged: a new file gives its data a good checksum.
    pub(super) fn merged(&self) -> Result<Arc<Base>, String> {
        if !crate::catalog::snapshot::is_intact(&self.base) {
            return Err("the index file is damaged".into());
        }
        if self.delta.is_empty() {
            return Ok(Arc::clone(&self.base));
        }
        build_base(self).map(Arc::new)
    }

    #[inline]
    pub(super) fn entries(&self) -> usize {
        self.base.entries() + self.delta.entries.len()
    }

    pub(super) fn live(&self) -> u64 {
        (self.entries() - 1).saturating_sub(self.deleted) as u64
    }

    pub(super) fn heap_bytes(&self) -> usize {
        let since_freeze = self.pending.since_freeze.as_ref().map_or(0, Vec::capacity);
        self.base.bytes().0 + self.delta.heap_bytes() + self.pending.changes.capacity() + since_freeze
    }

    pub(super) fn mapped_bytes(&self) -> usize {
        self.base.bytes().1
    }

    // --- Names: the base has the numbers 0..base_names(), sorted by (byte
    // length, text). The names after them came with changes, in any order.

    pub(super) fn names(&self) -> NameReader<'_> {
        NameReader::new(&self.base.names, Some(&self.delta.names))
    }

    #[inline]
    pub(super) fn base_names(&self) -> usize {
        self.base.names.count
    }

    #[inline]
    pub(super) fn name_count(&self) -> usize {
        self.base_names() + self.delta.names.len()
    }

    /// The length of a name in bytes. Reads no text.
    pub(super) fn name_len(&self, name: usize) -> usize {
        match name.checked_sub(self.base_names()) {
            Some(added) => self.delta.names.get(added).len(),
            None => self.base.names.len_of(name),
        }
    }

    /// `char_mask` of a name that is not in the base.
    #[inline]
    pub(super) fn added_name_mask(&self, name: usize) -> u32 {
        name.checked_sub(self.base_names()).and_then(|added| self.delta.masks.get(added)).copied().unwrap_or(0)
    }

    pub(super) fn name_filter(&self) -> NameFilter<'_> {
        NameFilter::new(self.base.filter.as_slice(), self.base_names())
    }

    /// The entries that the base has for a name, best place first.
    #[inline]
    pub(super) fn base_entries_of(&self, name: usize) -> Range<usize> {
        if name < self.base_names() { self.base.entries_of(name) } else { 0..0 }
    }

    /// The other entries of a name: base entries that changed but kept it, then
    /// new and renamed ones.
    pub(super) fn changed_entries_of(&self, name: usize) -> EntriesOf<'_> {
        EntriesOf { segment: self, name: name as u32, range: self.base_entries_of(name), link: self.delta.head(name) }
    }

    /// All entries of a name.
    pub(super) fn entries_of(&self, name: usize) -> impl Iterator<Item = u32> + '_ {
        let same = self.base_entries_of(name).filter(|&entry| !self.is_changed(entry)).map(|entry| entry as u32);
        same.chain(self.changed_entries_of(name))
    }

    /// The overlay has a new state of a base entry.
    #[inline]
    pub(super) fn is_changed(&self, entry: usize) -> bool {
        self.delta.change_of(entry).is_some()
    }

    /// The number of a base entry says its place among the entries of its name.
    pub(super) fn is_ordered(&self, entry: u32) -> bool {
        !self.moved_folder && (entry as usize) < self.base.entries() && !self.is_changed(entry as usize)
    }

    // --- Entries

    /// What the overlay holds for an entry.
    #[inline]
    fn overlay(&self, entry: usize) -> Option<&Entry> {
        match entry.checked_sub(self.base.entries()) {
            Some(added) => self.delta.entries.get(added),
            None => self.delta.change_of(entry),
        }
    }

    #[inline]
    pub(super) fn parent_of(&self, entry: usize) -> u32 {
        self.overlay(entry).map_or_else(|| self.base.parent_of(entry), |state| state.parent)
    }

    #[inline]
    pub(super) fn flags_of(&self, entry: usize) -> u16 {
        self.overlay(entry).map_or_else(|| self.base.flags_of(entry), |state| state.flags)
    }

    #[inline]
    pub(super) fn seq_of(&self, entry: usize) -> u16 {
        self.overlay(entry).map_or_else(|| self.base.seq_of(entry), |state| state.seq)
    }

    /// The lowercase name of an entry; `NONE` for the root.
    #[inline]
    pub(super) fn name_of(&self, entry: usize) -> u32 {
        self.overlay(entry).map_or_else(|| self.base.name_of(entry), |state| state.name)
    }

    /// The position of a base entry among the base entries of its name.
    fn nth_of_name(&self, entry: usize, name: u32) -> usize {
        entry.saturating_sub(self.base.entries_of(name as usize).start)
    }

    /// Adds the exact name of an entry to `out`. `name` is its lowercase name,
    /// with the text `lower`.
    fn push_exact(&self, entry: usize, name: u32, lower: &str, out: &mut String) {
        match self.overlay(entry).map_or(AS_BASE, |state| state.exact) {
            LOWERCASE => out.push_str(lower),
            AS_BASE => self.base.exact.push_to(out, name as usize, lower, || self.nth_of_name(entry, name)),
            exact => out.push_str(self.delta.exact.get(exact as usize)),
        }
    }

    pub(super) fn exact_name(&self, entry: usize) -> String {
        let (name, mut exact) = (self.name_of(entry), String::new());
        self.push_exact(entry, name, self.names().text(name as usize), &mut exact);
        exact
    }

    /// The number of a lowercase name, if an entry has or had it.
    pub(super) fn find_name(&self, lower: &str) -> Option<u32> {
        let added = || self.delta.names.find(lower).map(|added| self.base_names() as u32 + added);
        self.base.names.find(lower).or_else(added)
    }

    /// The length of the exact name of an entry.
    fn exact_len(&self, entry: usize) -> usize {
        match self.overlay(entry).map_or(AS_BASE, |state| state.exact) {
            LOWERCASE => self.name_len(self.name_of(entry) as usize),
            AS_BASE => {
                let name = self.base.name_of(entry);
                let len = self.base.names.len_of(name as usize);
                self.base.exact.len_of(name as usize, len, || self.nth_of_name(entry, name))
            }
            exact => self.delta.exact.get(exact as usize).len(),
        }
    }

    pub(super) fn entry_of(&self, record: u64) -> Option<u32> {
        if record >= MAX_RECORD {
            return None;
        }
        let record = record as u32;
        let entry = match self.delta.records.get(&record) {
            Some(&entry) => entry,
            None => self.base.records.get(record)?,
        };
        ((entry as usize) < self.entries()).then_some(entry)
    }

    fn chain_alive(&self, mut entry: u32) -> bool {
        for _ in 0..MAX_DEPTH {
            let flags = self.flags_of(entry as usize);
            if flags & (FLAG_DEAD | FLAG_EXCLUDED) != 0 {
                return false;
            }
            if flags & FLAG_ROOT != 0 || self.all_ancestors_live {
                return true;
            }
            entry = self.parent_of(entry as usize);
            if entry == NONE {
                return false;
            }
        }
        false
    }

    #[inline]
    pub(super) fn parent_alive(&self, entry: usize) -> bool {
        self.all_ancestors_live || self.chain_alive(self.parent_of(entry))
    }

    pub(super) fn accepts(&self, entry: u32) -> bool {
        self.flags_of(entry as usize) & FLAG_DIRECTORY != 0 && self.chain_alive(entry)
    }

    /// The entry of a folder that can have entries.
    pub(super) fn folder_of(&self, record: u64) -> Option<u32> {
        self.entry_of(record).filter(|&entry| self.accepts(entry))
    }

    fn descends_from(&self, mut from: u32, ancestor: u32) -> bool {
        for _ in 0..MAX_DEPTH {
            if from == ancestor {
                return true;
            }
            if from as usize >= self.entries() {
                return false;
            }
            from = self.parent_of(from as usize);
        }
        true
    }

    pub(super) fn path_of(&self, entry: u32) -> String {
        let mut chain: Vec<u32> = Vec::with_capacity(16);
        let mut current = entry;
        while (current as usize) < self.entries() && chain.len() < MAX_DEPTH {
            if self.flags_of(current as usize) & FLAG_ROOT != 0 {
                break;
            }
            chain.push(current);
            current = self.parent_of(current as usize);
        }
        let mut path = String::with_capacity(self.root_path.len() + 24 * chain.len());
        path.push_str(&self.root_path);
        let mut names = self.names();
        for &entry in chain.iter().rev() {
            self.push_step(entry as usize, &mut names, &mut path);
        }
        path
    }

    /// Adds a backslash and the exact name of an entry to `path`.
    fn push_step(&self, entry: usize, names: &mut NameReader<'_>, path: &mut String) {
        path.push('\\');
        let name = self.name_of(entry);
        self.push_exact(entry, name, names.text(name as usize), path);
    }

    /// Builds many paths: it keeps the paths of the folders on the way.
    pub(super) fn paths(&self) -> PathReader<'_> {
        PathReader { segment: self, names: self.names(), folders: IdMap::default(), chain: Vec::new() }
    }

    pub(super) fn places_of(&self, entry: u32) -> u32 {
        let (mut depth, mut length, mut current) = (0u32, 0u32, entry);
        let mut base = 0;
        for _ in 0..MAX_DEPTH {
            if current as usize >= self.entries() {
                break;
            }
            if self.flags_of(current as usize) & FLAG_ROOT != 0 {
                base = self.root_places;
                break;
            }
            depth += 1;
            length += 1 + self.exact_len(current as usize) as u32;
            current = self.parent_of(current as usize);
        }
        let depth = ((base >> 16) + depth).min(0xffff);
        let length = ((base & 0xffff) + length).min(0xffff);
        depth << 16 | length
    }

    // --- Changes

    /// The location penalty steps of the entries in `folder`.
    fn below_of(&mut self, folder: u32) -> u8 {
        if let Some(&steps) = self.delta.below.get(&folder) {
            return steps;
        }
        let mut path = self.path_of(folder);
        path.push('\\');
        let steps = (path_penalty(&path, "") / PENALTY_STEP) as u8;
        if self.delta.below.len() >= MAX_BELOW {
            self.delta.below.clear();
        }
        self.delta.below.insert(folder, steps);
        steps
    }

    /// The numbers of a lowercase name and of the exact name. New names get one.
    fn intern(&mut self, name: &str, lower: &str) -> Option<(u32, u32)> {
        let number = match self.delta.names.find(lower) {
            Some(added) => self.base_names() as u32 + added,
            None => match self.base.names.find(lower) {
                Some(number) => number,
                None => u32::try_from(self.base_names()).ok()?.checked_add(self.delta.intern_name(lower)?)?,
            },
        };
        let exact = if lower == name { LOWERCASE } else { self.delta.exact.intern(name)? };
        Some((number, exact))
    }

    /// The present state of an entry, to change it.
    fn state_of(&self, entry: u32) -> Entry {
        let index = entry as usize;
        self.overlay(index).copied().unwrap_or_else(|| Entry {
            parent: self.base.parent_of(index),
            name: self.base.name_of(index),
            exact: AS_BASE,
            link: NONE,
            flags: self.base.flags_of(index),
            seq: self.base.seq_of(index),
        })
    }

    fn set_state(&mut self, entry: u32, state: Entry) {
        let base_entries = self.base.entries();
        match (entry as usize).checked_sub(base_entries) {
            None => self.delta.change(entry, state, base_entries),
            Some(added) => {
                if let Some(slot) = self.delta.entries.get_mut(added) {
                    *slot = state;
                }
            }
        }
    }

    /// The base lists this entry under this name, whatever the overlay says.
    fn listed_by_base(&self, name: u32, entry: u32) -> bool {
        (entry as usize) < self.base.entries() && self.base.name_of(entry as usize) == name
    }

    /// The link of an entry that has the name `name` from now on.
    fn link(&mut self, name: u32, entry: u32) -> u32 {
        if self.listed_by_base(name, entry) { NONE } else { self.delta.link(name, entry) }
    }

    fn kill(&mut self, entry: u32) -> bool {
        let state = self.state_of(entry);
        if state.flags & (FLAG_DEAD | FLAG_ROOT) != 0 {
            return false;
        }
        self.set_state(entry, Entry { flags: state.flags | FLAG_DEAD, ..state });
        self.deleted += 1;
        // Entries can be left below a dead folder.
        self.all_ancestors_live &= state.flags & FLAG_DIRECTORY == 0;
        true
    }

    /// Applies a change and keeps it for the log. False when it had no effect.
    pub(super) fn apply(&mut self, change: &FsChange) -> bool {
        let changed = self.apply_one(change);
        self.pending.keep(change, changed);
        changed
    }

    fn apply_one(&mut self, change: &FsChange) -> bool {
        match change {
            FsChange::Upsert(node) => self.upsert(node),
            FsChange::Remove { record, seq } => match self.entry_of(*record) {
                Some(entry) if self.seq_of(entry as usize) == *seq => self.kill(entry),
                _ => false,
            },
        }
    }

    fn upsert(&mut self, node: &FsNode) -> bool {
        if node.record >= MAX_RECORD || node.record == self.meta.root_record {
            return false;
        }
        let existing = self.entry_of(node.record);
        let parent = self.folder_of(node.parent_record).filter(|_| node.parent_record != node.record);
        let Some(parent) = parent else {
            return existing.is_some_and(|entry| self.kill(entry));
        };
        match existing {
            Some(entry)
                if self.seq_of(entry as usize) == node.seq
                    && (self.flags_of(entry as usize) & FLAG_DIRECTORY != 0) == node.is_dir =>
            {
                self.update_in_place(entry, node, parent)
            }
            existing => {
                let killed = existing.is_some_and(|entry| self.kill(entry));
                self.insert(node, parent).is_some() || killed
            }
        }
    }

    fn insert(&mut self, node: &FsNode, parent: u32) -> Option<()> {
        let index = u32::try_from(self.entries()).ok().filter(|&index| index != NONE)?;
        let lower = lowercase(&node.name);
        let (name, exact) = self.intern(&node.name, &lower)?;
        let flags = self.flags_for(node, parent, &lower);
        let link = self.link(name, index);
        self.delta.entries.push(Entry { parent, name, exact, link, flags, seq: node.seq });
        self.delta.records.insert(node.record as u32, index);
        Some(())
    }

    fn flags_for(&mut self, node: &FsNode, parent: u32, lower: &str) -> u16 {
        let steps = u16::from(self.below_of(parent)).max((file_name_penalty(lower) / PENALTY_STEP) as u16);
        node.kind_flags() | (steps & FLAG_PENALTY_MASK)
    }

    fn update_in_place(&mut self, entry: u32, node: &FsNode, parent: u32) -> bool {
        let old = self.state_of(entry);
        let was_dead = old.flags & FLAG_DEAD != 0;
        let lower = lowercase(&node.name);
        let mut held = String::new();
        self.push_exact(entry as usize, old.name, self.names().text(old.name as usize), &mut held);
        let same_name = held == node.name;
        let same_place = same_name && old.parent == parent;
        if !was_dead && same_place && old.flags & FLAG_EXCLUDED == node.kind_flags() & FLAG_EXCLUDED {
            return false;
        }
        if node.is_dir && old.parent != parent && self.descends_from(parent, entry) {
            return self.kill(entry);
        }
        let (name, exact) = if same_name {
            (old.name, old.exact)
        } else {
            match self.intern(&node.name, &lower) {
                Some(numbers) => numbers,
                None => {
                    self.kill(entry);
                    return true;
                }
            }
        };
        if node.is_dir && !same_place {
            self.moved_folder = true;
            self.delta.below.clear();
        }
        let flags = self.flags_for(node, parent, &lower);
        let link = if old.name == name { old.link } else { self.link(name, entry) };
        self.set_state(entry, Entry { parent, name, exact, link, flags, ..old });
        if flags & FLAG_EXCLUDED != 0 {
            self.all_ancestors_live = false;
        }
        if was_dead {
            self.deleted = self.deleted.saturating_sub(1);
        }
        true
    }

    /// Searches lose time on entries below dead folders. A new base has none.
    pub(super) fn has_many_hidden(&self) -> bool {
        let hidden = self.hidden_seen.load(AtomicOrdering::Relaxed);
        hidden > (self.entries() / super::HIDDEN_SHARE).max(super::MIN_HIDDEN)
    }
}

/// See `Segment::paths`.
pub(super) struct PathReader<'a> {
    segment: &'a Segment,
    names: NameReader<'a>,
    folders: IdMap<String>,
    chain: Vec<u32>,
}

impl PathReader<'_> {
    pub(super) fn path(&mut self, entry: u32) -> String {
        let segment = self.segment;
        // Up to the root, or to a folder whose path is known.
        self.chain.clear();
        let mut current = entry;
        let mut path = loop {
            let known = (current as usize) < segment.entries() && self.chain.len() < MAX_DEPTH;
            if !known || segment.flags_of(current as usize) & FLAG_ROOT != 0 {
                break segment.root_path.clone();
            }
            if let Some(folder) = self.folders.get(&current) {
                break folder.clone();
            }
            self.chain.push(current);
            current = segment.parent_of(current as usize);
        };
        while let Some(current) = self.chain.pop() {
            segment.push_step(current as usize, &mut self.names, &mut path);
            if !self.chain.is_empty() {
                self.folders.insert(current, path.clone());
            }
        }
        path
    }
}

/// See `Segment::changed_entries_of`.
pub(super) struct EntriesOf<'a> {
    segment: &'a Segment,
    name: u32,
    range: Range<usize>,
    link: u32,
}

impl Iterator for EntriesOf<'_> {
    type Item = u32;

    #[inline]
    fn next(&mut self) -> Option<u32> {
        let delta = &self.segment.delta;
        while let Some(entry) = delta.next_change(&mut self.range) {
            if delta.change_of(entry).is_some_and(|state| state.name == self.name) {
                return Some(entry as u32);
            }
        }
        // A link is always newer than the one before it, so this ends.
        while let Some((entry, before)) = delta.linked(self.link) {
            let link = std::mem::replace(&mut self.link, before);
            if self.segment.overlay(entry as usize).is_some_and(|state| state.link == link) {
                return Some(entry);
            }
        }
        None
    }
}

impl Source for Segment {
    fn root_path(&self) -> &str {
        &self.root_path
    }

    fn entries(&self) -> usize {
        self.entries()
    }

    fn parent_of(&self, entry: usize) -> u32 {
        self.parent_of(entry)
    }

    fn flags_of(&self, entry: usize) -> u16 {
        self.flags_of(entry)
    }

    fn seq_of(&self, entry: usize) -> u16 {
        self.seq_of(entry)
    }

    fn name_of(&self, entry: usize) -> u32 {
        self.name_of(entry)
    }

    fn push_exact_name(&self, entry: usize, lower: &str, out: &mut String) {
        self.push_exact(entry, self.name_of(entry), lower, out);
    }

    fn exact_len(&self, entry: usize) -> usize {
        self.exact_len(entry)
    }

    fn sorted_names(&self) -> Vec<u32> {
        let added = |number: u32| self.delta.names.get(number as usize);
        let mut new: Vec<u32> = (0..self.delta.names.len() as u32).collect();
        new.sort_unstable_by(|&a, &b| by_len(added(a), added(b)));
        let mut order = Vec::with_capacity(self.name_count());
        let mut reader = self.names();
        let mut done = 0u32;
        for number in new {
            let name = added(number);
            let within = self.base.names.of_len(name.len());
            let before = reader.partition_point(within, |held| by_len(held, name).is_lt()) as u32;
            order.extend(done..before);
            done = done.max(before);
            order.push(self.base_names() as u32 + number);
        }
        order.extend(done..self.base_names() as u32);
        order
    }

    fn texts(&self) -> impl Texts + '_ {
        self.names()
    }

    fn records(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        let mut changed: Vec<(u32, u32)> = self.delta.records.iter().map(|(&record, &entry)| (record, entry)).collect();
        changed.sort_unstable();
        let mut changed = changed.into_iter().peekable();
        let mut held = self.base.records.iter().peekable();
        std::iter::from_fn(move || match (held.peek(), changed.peek()) {
            (Some(old), Some(new)) if old.0 < new.0 => held.next(),
            (Some(old), Some(new)) => {
                if old.0 == new.0 {
                    held.next();
                }
                changed.next()
            }
            (Some(_), None) => held.next(),
            (None, _) => changed.next(),
        })
    }

    fn new_penalties(&self) -> bool {
        self.moved_folder
    }

    fn symbols(&self) -> Option<(Symbols, u32)> {
        let names = &self.base.names;
        let fits = self.name_count() / 2 <= names.trained_on as usize;
        fits.then(|| (names.symbols.clone(), names.trained_on))
    }
}
