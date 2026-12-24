//! The change overlay of a segment: what the journal changed since the base
//! was written. It holds no memory until the first change.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;

use super::search::char_mask;
use super::{MAX_NAME_BYTES, NONE};

/// Hashes the `u32` keys of the overlay maps: one multiplication.
#[derive(Default)]
pub(super) struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|&byte| self.write_u64(u64::from(byte)));
    }

    fn write_u32(&mut self, id: u32) {
        self.write_u64(u64::from(id));
    }

    fn write_u64(&mut self, id: u64) {
        let mixed = (self.0 ^ id).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = mixed ^ (mixed >> 32);
    }
}

pub(super) type IdMap<V> = HashMap<u32, V, BuildHasherDefault<IdHasher>>;

fn map_bytes<V>(map: &IdMap<V>) -> usize {
    map.capacity() * (std::mem::size_of::<(u32, V)>() + 1)
}

/// Distinct texts, numbered in the order they came.
#[derive(Clone, Default)]
pub(super) struct TextPool {
    text: String,
    ends: Vec<u32>,
    /// Open addressing: text number + 1, 0 is free.
    table: Vec<u32>,
}

impl TextPool {
    pub(super) fn len(&self) -> usize {
        self.ends.len()
    }

    pub(super) fn get(&self, number: usize) -> &str {
        let Some(&end) = self.ends.get(number) else {
            return "";
        };
        let start = if number == 0 { 0 } else { self.ends[number - 1] as usize };
        self.text.get(start..end as usize).unwrap_or("")
    }

    /// The slot of `text`, or the free slot where it belongs.
    fn slot(&self, text: &str) -> usize {
        let mask = self.table.len() - 1;
        let mut slot = text_hash(text) as usize & mask;
        while self.table[slot] != 0 && self.get(self.table[slot] as usize - 1) != text {
            slot = (slot + 1) & mask;
        }
        slot
    }

    pub(super) fn find(&self, text: &str) -> Option<u32> {
        if self.table.is_empty() {
            return None;
        }
        self.table[self.slot(text)].checked_sub(1)
    }

    /// The number of `text`, which is new or known. `None` when the pool is full.
    pub(super) fn intern(&mut self, text: &str) -> Option<u32> {
        if (self.len() + 1) * 8 > self.table.len() * 5 {
            self.table = vec![0; (self.table.len() * 2).max(64)];
            for number in 0..self.len() {
                let slot = self.slot(self.get(number));
                self.table[slot] = number as u32 + 1;
            }
        }
        let slot = self.slot(text);
        if self.table[slot] != 0 {
            return Some(self.table[slot] - 1);
        }
        let end = u32::try_from(self.text.len() + text.len()).ok()?;
        self.text.push_str(text);
        self.ends.push(end);
        self.table[slot] = self.ends.len() as u32;
        Some(self.ends.len() as u32 - 1)
    }

    fn heap_bytes(&self) -> usize {
        self.text.capacity() + 4 * (self.ends.capacity() + self.table.capacity())
    }
}

fn text_hash(text: &str) -> u64 {
    let mut hasher = IdHasher(text.len() as u64);
    let (words, rest) = text.as_bytes().as_chunks::<8>();
    words.iter().for_each(|&word| hasher.write_u64(u64::from_le_bytes(word)));
    let mut word = [0u8; 8];
    word[..rest.len()].copy_from_slice(rest);
    hasher.write_u64(u64::from_le_bytes(word));
    hasher.finish()
}

/// `Entry::exact`: the name is all lowercase.
pub(super) const LOWERCASE: u32 = u32::MAX;
/// `Entry::exact`: a base entry that keeps its exact name.
pub(super) const AS_BASE: u32 = u32::MAX - 1;

/// A new entry, or the present state of a base entry that changed.
#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub(super) parent: u32,
    /// The lowercase name: base names first, then the names of the overlay.
    pub(super) name: u32,
    /// A number in `Delta::exact`, `LOWERCASE` or `AS_BASE`.
    pub(super) exact: u32,
    /// Its place in `Delta::links`; `NONE` when the base lists it by its name.
    pub(super) link: u32,
    pub(super) flags: u16,
    pub(super) seq: u16,
}

/// Base entries that share a bit of `Delta::touched`.
const TOUCHED_GROUP: usize = 64;

#[derive(Clone, Default)]
pub(super) struct Delta {
    /// Lowercase names that the base does not have, and their letter masks.
    pub(super) names: TextPool,
    pub(super) masks: Vec<u32>,
    /// Exact names that differ from the lowercase name.
    pub(super) exact: TextPool,
    /// New entries. Their numbers come after the base entries.
    pub(super) entries: Vec<Entry>,
    /// Base entries that changed.
    pub(super) changed: IdMap<Entry>,
    /// One bit for each group of base entries: one of them changed.
    touched: Vec<u64>,
    /// Lowercase name -> its newest link.
    heads: IdMap<u32>,
    /// The new and renamed entries of each name: (entry, the link before it).
    /// A rename adds a link. The old one is not the entry's `link` any more,
    /// so it does not count.
    links: Vec<(u32, u32)>,
    pub(super) records: IdMap<u32>,
    /// Folder -> the location penalty of what is in it, in steps.
    pub(super) below: IdMap<u8>,
}

impl Delta {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.changed.is_empty() && self.records.is_empty()
    }

    /// The number of new and changed entries.
    pub(super) fn len(&self) -> usize {
        self.entries.len() + self.changed.len()
    }

    /// The present state of a base entry, if it changed.
    #[inline]
    pub(super) fn change_of(&self, entry: usize) -> Option<&Entry> {
        let group = entry / TOUCHED_GROUP;
        if self.touched.get(group / 64)? >> (group % 64) & 1 == 0 {
            return None;
        }
        self.changed.get(&(entry as u32))
    }

    /// Takes the next base entry out of `range` that can have changed.
    pub(super) fn next_change(&self, range: &mut Range<usize>) -> Option<usize> {
        while let Some(entry) = range.next() {
            let group = entry / TOUCHED_GROUP;
            if self.touched.get(group / 64)? >> (group % 64) & 1 == 1 {
                return Some(entry);
            }
            range.start = ((group + 1) * TOUCHED_GROUP).min(range.end);
        }
        None
    }

    /// Sets the state of one of the `base_entries` base entries.
    pub(super) fn change(&mut self, entry: u32, state: Entry, base_entries: usize) {
        if self.touched.is_empty() {
            self.touched = vec![0; base_entries.div_ceil(TOUCHED_GROUP * 64)];
        }
        let group = entry as usize / TOUCHED_GROUP;
        if let Some(word) = self.touched.get_mut(group / 64) {
            *word |= 1 << (group % 64);
            self.changed.insert(entry, state);
        }
    }

    /// Adds a lowercase name that the base does not have. Returns its number
    /// in the overlay. A base takes no empty name.
    pub(super) fn intern_name(&mut self, lower: &str) -> Option<u32> {
        if lower.is_empty() || lower.len() > MAX_NAME_BYTES {
            return None;
        }
        let number = self.names.intern(lower)?;
        if number as usize == self.masks.len() {
            self.masks.push(char_mask(lower));
        }
        Some(number)
    }

    /// Lists `entry` under `name`. Returns its link.
    pub(super) fn link(&mut self, name: u32, entry: u32) -> u32 {
        let link = self.links.len() as u32;
        let before = self.heads.insert(name, link);
        self.links.push((entry, before.unwrap_or(NONE)));
        link
    }

    /// (entry, the link before it)
    #[inline]
    pub(super) fn linked(&self, link: u32) -> Option<(u32, u32)> {
        self.links.get(link as usize).copied()
    }

    /// The newest link of a name, or `NONE`.
    #[inline]
    pub(super) fn head(&self, name: usize) -> u32 {
        if self.heads.is_empty() {
            return NONE;
        }
        self.heads.get(&(name as u32)).copied().unwrap_or(NONE)
    }

    pub(super) fn heap_bytes(&self) -> usize {
        self.names.heap_bytes()
            + self.exact.heap_bytes()
            + 4 * self.masks.capacity()
            + 8 * self.touched.capacity()
            + self.entries.capacity() * std::mem::size_of::<Entry>()
            + self.links.capacity() * std::mem::size_of::<(u32, u32)>()
            + map_bytes(&self.changed)
            + map_bytes(&self.heads)
            + map_bytes(&self.records)
            + map_bytes(&self.below)
    }
}
