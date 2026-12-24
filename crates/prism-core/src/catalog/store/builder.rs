//! Transient segment construction and compaction builder.
//!
//! Interning hash tables exist only while building or compacting a volume and
//! are dropped as soon as `SegmentBuilder::finish` produces an immutable `Base`.

use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;

use rayon::prelude::*;

use super::buf::{Buf, TextBuf};
use super::search::char_mask;
use super::{
    root_places_of, Base, Delta, FsNode, Segment, VolumeMeta, FLAG_DEAD, FLAG_DIRECTORY,
    FLAG_EXCLUDED, FLAG_PENALTY_MASK, FLAG_ROOT, LEN_BUCKETS, MAX_DEPTH, MAX_RECORD,
    MIN_TABLE_SLOTS, NONE, PENALTY_STEP, ROOT_ENTRY, TABLE_LOAD_DENOMINATOR,
    TABLE_LOAD_NUMERATOR, VARIANT_TAG,
};
use crate::catalog::search::{file_name_penalty, folder_penalty_hint, path_penalty, FolderPenalty};

/// Transient open-addressing string table used only while building or
/// compacting a segment. Dropped immediately once `SegmentBuilder::finish` runs.
#[derive(Default)]
struct NamesBuilder {
    text: String,
    ends: Vec<u32>,
    masks: Vec<u32>,
    heads: Vec<u32>,
    table: Vec<u32>,
}

impl NamesBuilder {
    fn name(&self, name: usize) -> &str {
        let start = if name == 0 { 0 } else { self.ends[name - 1] as usize };
        &self.text[start..self.ends[name] as usize]
    }

    fn intern(&mut self, name: &str, hash: u64) -> Option<u32> {
        if (self.ends.len() + 1) * TABLE_LOAD_DENOMINATOR > self.table.len() * TABLE_LOAD_NUMERATOR {
            self.rehash((self.table.len() * 2).max(MIN_TABLE_SLOTS));
        }
        let mask = self.table.len() - 1;
        let mut slot = slot_of(hash, mask);
        loop {
            match self.table[slot] {
                0 => break,
                stored if self.name(stored as usize - 1) == name => return Some(stored - 1),
                _ => slot = (slot + 1) & mask,
            }
        }
        let end = u32::try_from(self.text.len() + name.len()).ok()?;
        let number = u32::try_from(self.ends.len()).ok().filter(|&n| n < VARIANT_TAG)?;
        self.text.push_str(name);
        self.ends.push(end);
        self.masks.push(char_mask(name));
        self.heads.push(NONE);
        self.table[slot] = number + 1;
        Some(number)
    }

    fn rehash(&mut self, slots: usize) {
        let mut table = vec![0u32; slots];
        let mask = slots - 1;
        for number in 0..self.ends.len() {
            let mut slot = slot_of(name_hash(self.name(number)), mask);
            while table[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            table[slot] = number as u32 + 1;
        }
        self.table = table;
    }
}

#[derive(Default)]
struct VariantsBuilder {
    text: String,
    ends: Vec<u32>,
    lower: Vec<u32>,
    table: Vec<u32>,
}

impl VariantsBuilder {
    fn text_of(&self, variant: usize) -> &str {
        let start = if variant == 0 { 0 } else { self.ends[variant - 1] as usize };
        &self.text[start..self.ends[variant] as usize]
    }

    fn intern(&mut self, name: &str, lower: u32, hash: u64) -> Option<u32> {
        if (self.ends.len() + 1) * TABLE_LOAD_DENOMINATOR > self.table.len() * TABLE_LOAD_NUMERATOR {
            self.rehash((self.table.len() * 2).max(MIN_TABLE_SLOTS));
        }
        let mask = self.table.len() - 1;
        let mut slot = slot_of(hash, mask);
        loop {
            match self.table[slot] {
                0 => break,
                stored if self.text_of(stored as usize - 1) == name => return Some(stored - 1),
                _ => slot = (slot + 1) & mask,
            }
        }
        let number = u32::try_from(self.ends.len()).ok().filter(|&n| n < VARIANT_TAG)?;
        let end = u32::try_from(self.text.len() + name.len()).ok()?;
        self.text.push_str(name);
        self.ends.push(end);
        self.lower.push(lower);
        self.table[slot] = number + 1;
        Some(number)
    }

    fn rehash(&mut self, slots: usize) {
        let mut table = vec![0u32; slots];
        let mask = slots - 1;
        for number in 0..self.ends.len() {
            let mut slot = slot_of(name_hash(self.text_of(number)), mask);
            while table[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            table[slot] = number as u32 + 1;
        }
        self.table = table;
    }
}

pub(super) struct SegmentBuilder {
    id: u64,
    pub(super) meta: VolumeMeta,
    root_path: String,
    names: NamesBuilder,
    variants: VariantsBuilder,
    pub(super) parent: Vec<u32>,
    pub(super) display: Vec<u32>,
    pub(super) flags: Vec<u16>,
    pub(super) seq: Vec<u16>,
    pub(super) next: Vec<u32>,
    records: HashMap<u32, u32>,
    pub(super) deleted: usize,
}

impl SegmentBuilder {
    pub(super) fn new(id: u64, meta: VolumeMeta) -> Self {
        let root_path = meta.mount_path.trim_end_matches('\\').to_string();
        let mut builder = Self {
            id,
            root_path,
            names: NamesBuilder::default(),
            variants: VariantsBuilder::default(),
            parent: vec![NONE],
            display: vec![NONE],
            flags: vec![FLAG_ROOT | FLAG_DIRECTORY],
            seq: vec![0],
            next: vec![NONE],
            records: HashMap::new(),
            deleted: 0,
            meta,
        };
        builder.set_record(builder.meta.root_record, ROOT_ENTRY);
        builder
    }

    pub(super) fn entry_of(&self, record: u64) -> Option<u32> {
        if record >= MAX_RECORD {
            return None;
        }
        self.records.get(&(record as u32)).copied()
    }

    pub(super) fn set_record(&mut self, record: u64, entry: u32) {
        if record < MAX_RECORD && entry != NONE {
            self.records.insert(record as u32, entry);
        }
    }

    fn display_name(&self, entry: usize) -> &str {
        let display = self.display[entry];
        if display & VARIANT_TAG == 0 {
            self.names.name(display as usize)
        } else {
            self.variants.text_of((display & !VARIANT_TAG) as usize)
        }
    }

    pub(super) fn lower_of_display(&self, display: u32) -> u32 {
        if display & VARIANT_TAG == 0 {
            display
        } else {
            self.variants.lower[(display & !VARIANT_TAG) as usize]
        }
    }

    fn path_of(&self, entry: u32) -> String {
        let mut chain: Vec<u32> = Vec::with_capacity(16);
        let mut current = entry;
        while current != NONE && chain.len() < MAX_DEPTH {
            if self.flags[current as usize] & FLAG_ROOT != 0 {
                break;
            }
            chain.push(current);
            current = self.parent[current as usize];
        }
        let length = self.root_path.len()
            + chain.iter().map(|&e| 1 + self.display_name(e as usize).len()).sum::<usize>();
        let mut path = String::with_capacity(length);
        path.push_str(&self.root_path);
        for &e in chain.iter().rev() {
            path.push('\\');
            path.push_str(self.display_name(e as usize));
        }
        path
    }

    fn root_below(&self) -> u8 {
        let mut path = self.root_path.clone();
        path.push('\\');
        (path_penalty(&path, "") / PENALTY_STEP) as u8
    }

    fn below_of(&self, dir: u32) -> u8 {
        let mut path = self.path_of(dir);
        path.push('\\');
        (path_penalty(&path, "") / PENALTY_STEP) as u8
    }

    fn folder_below(&self, dir: u32, parent_below: u8, lower: &str) -> u8 {
        let parent_penalty = i32::from(parent_below) * PENALTY_STEP;
        match folder_penalty_hint(lower, parent_penalty) {
            FolderPenalty::Unchanged => parent_below,
            FolderPenalty::Exact(value) => (value / PENALTY_STEP) as u8,
            FolderPenalty::NeedFullPath => self.below_of(dir),
        }
    }

    pub(super) fn intern_name(&mut self, name: &str, lower: &str) -> Option<(u32, u32)> {
        let lower_number = self.names.intern(lower, name_hash(lower))?;
        if lower == name {
            return Some((lower_number, lower_number));
        }
        let variant = self.variants.intern(name, lower_number, name_hash(name))?;
        Some((VARIANT_TAG | variant, lower_number))
    }

    pub(super) fn link(&mut self, name: u32, entry: u32) {
        let head = self.names.heads[name as usize];
        self.next[entry as usize] = head;
        self.names.heads[name as usize] = entry;
    }

    fn push_entry(
        &mut self,
        node: &FsNode,
        parent: u32,
        parent_below: u8,
        lower_scratch: &mut String,
    ) -> Option<(u32, u8)> {
        let index = u32::try_from(self.parent.len()).ok().filter(|&i| i != NONE)?;
        let lower = lowercase_into(&node.name, lower_scratch);
        let (display, lower_number) = self.intern_name(&node.name, lower)?;
        let flags = Segment::entry_flags(parent_below, node, lower);
        self.parent.push(parent);
        self.display.push(display);
        self.flags.push(flags);
        self.seq.push(node.seq);
        self.next.push(NONE);
        self.link(lower_number, index);
        self.set_record(node.record, index);
        let dir_below = if node.is_dir && !node.excluded {
            self.folder_below(index, parent_below, lower)
        } else {
            0
        };
        Some((index, dir_below))
    }

    pub(super) fn recompute_penalties(&mut self) {
        let count = self.parent.len();
        let mut done = vec![false; count];
        let mut below = vec![0u8; count];
        done[0] = true;
        below[0] = self.root_below();
        let mut stack: Vec<usize> = Vec::new();
        for start in 1..count {
            if done[start] {
                continue;
            }
            stack.clear();
            let mut current = start;
            let mut base_missing = false;
            loop {
                stack.push(current);
                let parent = self.parent[current];
                if parent == NONE || stack.len() > MAX_DEPTH {
                    base_missing = true;
                    break;
                }
                if done[parent as usize] {
                    break;
                }
                current = parent as usize;
            }
            for (position, &entry) in stack.iter().enumerate().rev() {
                let top = position + 1 == stack.len();
                let parent = self.parent[entry];
                let parent_below = if top && base_missing { 0 } else { below[parent as usize] };
                let lower = self.names.name(self.lower_of_display(self.display[entry]) as usize);
                let penalty = (i32::from(parent_below) * PENALTY_STEP).max(file_name_penalty(lower));
                let flags = self.flags[entry];
                self.flags[entry] = (flags & !FLAG_PENALTY_MASK)
                    | ((penalty / PENALTY_STEP) as u16 & FLAG_PENALTY_MASK);
                if flags & FLAG_DIRECTORY != 0 && flags & FLAG_EXCLUDED == 0 {
                    below[entry] = self.folder_below(entry as u32, parent_below, lower);
                }
                done[entry] = true;
            }
        }
    }

    /// Freezes the built arrays into a compact `Segment`, sorting unique
    /// lowercase names in parallel by `(byte_len, lex)` so searches get O(1)
    /// length skips, O(1) name tie-breaking, and exact `(score, name)` pruning.
    pub(super) fn finish(mut self) -> Segment {
        let name_count = self.names.ends.len();
        let mut counts = [0u32; LEN_BUCKETS];
        for idx in 0..name_count {
            let start = if idx == 0 { 0 } else { self.names.ends[idx - 1] as usize };
            let len = self.names.ends[idx] as usize - start;
            counts[len.min(256)] += 1;
        }
        let mut len_offsets = [0u32; LEN_BUCKETS];
        let mut acc = 0u32;
        for l in 0..LEN_BUCKETS {
            len_offsets[l] = acc;
            acc += counts[l];
        }

        let mut cursor = len_offsets;
        let mut buckets: Vec<u32> = vec![0; name_count];
        for idx in 0..name_count {
            let b = self.names.name(idx).len().min(256);
            let pos = cursor[b] as usize;
            cursor[b] += 1;
            buckets[pos] = idx as u32;
        }

        let old_text = &self.names.text;
        let old_ends = &self.names.ends;
        let old_slice = |idx: u32| -> &str {
            let i = idx as usize;
            let start = if i == 0 { 0 } else { old_ends[i - 1] as usize };
            &old_text[start..old_ends[i] as usize]
        };

        let mut rest = buckets.as_mut_slice();
        let mut slices: Vec<(usize, &mut [u32])> = Vec::with_capacity(LEN_BUCKETS);
        for (l, &count) in counts.iter().enumerate() {
            let (head, tail) = rest.split_at_mut(count as usize);
            if head.len() > 1 {
                slices.push((l, head));
            }
            rest = tail;
        }
        slices.into_par_iter().for_each(|(l, slice)| {
            if l < 256 {
                slice.sort_unstable_by(|&a, &b| old_slice(a).cmp(old_slice(b)));
            } else {
                slice.sort_unstable_by(|&a, &b| {
                    let (sa, sb) = (old_slice(a), old_slice(b));
                    sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb))
                });
            }
        });

        let mut new_text = String::with_capacity(self.names.text.len());
        let mut new_ends = Vec::with_capacity(name_count);
        let mut new_masks = Vec::with_capacity(name_count);
        let mut new_heads = Vec::with_capacity(name_count);
        let mut remap = vec![0u32; name_count];
        for (new_idx, &old_idx) in buckets.iter().enumerate() {
            let oi = old_idx as usize;
            let s = old_slice(old_idx);
            new_text.push_str(s);
            new_ends.push(new_text.len() as u32);
            new_masks.push(self.names.masks[oi]);
            new_heads.push(self.names.heads[oi]);
            remap[oi] = new_idx as u32;
        }
        drop(buckets);
        drop(self.names);

        for lower in &mut self.variants.lower {
            *lower = remap[*lower as usize];
        }
        for display in self.display.iter_mut().skip(1) {
            if *display != NONE && *display & VARIANT_TAG == 0 {
                *display = remap[*display as usize];
            }
        }
        drop(remap);

        let mut pairs: Vec<(u32, u32)> = self.records.into_iter().collect();
        pairs.par_sort_unstable_by_key(|&(rec, _)| rec);
        let mut record_keys = Vec::with_capacity(pairs.len());
        let mut record_vals = Vec::with_capacity(pairs.len());
        for (k, v) in pairs {
            record_keys.push(k);
            record_vals.push(v);
        }
        let all_ancestors_live = self.deleted == 0
            && (1..self.parent.len()).all(|entry| {
                let p = self.parent[entry];
                (p as usize) < entry && self.flags[p as usize] & (FLAG_DEAD | FLAG_EXCLUDED) == 0
            });
        let base = Base {
            len_offsets,
            names_text: TextBuf::from_string(new_text),
            names_ends: Buf::owned(new_ends),
            names_masks: Buf::owned(new_masks),
            names_heads: Buf::owned(new_heads),
            variants_text: TextBuf::from_string(self.variants.text),
            variants_ends: Buf::owned(self.variants.ends),
            variants_lower: Buf::owned(self.variants.lower),
            parent: Buf::owned(self.parent),
            display: Buf::owned(self.display),
            flags: Buf::owned(self.flags),
            seq: Buf::owned(self.seq),
            next: Buf::owned(self.next),
            record_keys: Buf::owned(record_keys),
            record_vals: Buf::owned(record_vals),
        };
        let root_places = root_places_of(&self.root_path);
        Segment {
            id: self.id,
            slot: 0,
            meta: self.meta,
            root_path: self.root_path,
            root_places,
            base,
            delta: Delta::default(),
            deleted: self.deleted,
            all_ancestors_live,
            hidden_seen: AtomicUsize::new(0),
            filter: Default::default(),
            log: None,
            save_log: None,
        }
    }
}

impl Segment {
    pub(super) fn build(id: u64, meta: VolumeMeta, nodes: impl IntoIterator<Item = FsNode>) -> Self {
        Self::build_batched(id, meta, std::iter::once(nodes.into_iter().collect()))
    }

    pub(super) fn build_batched(
        id: u64,
        meta: VolumeMeta,
        batches: impl IntoIterator<Item = Vec<FsNode>>,
    ) -> Self {
        let mut builder = SegmentBuilder::new(id, meta);
        let mut below = vec![builder.root_below()];
        let mut waiting: HashMap<u64, Vec<FsNode>> = HashMap::new();
        let mut work = Vec::new();
        let mut lower_scratch = String::with_capacity(256);
        for batch in batches {
            for incoming in batch {
                let mut current = Some(incoming);
                while let Some(node) = current.take().or_else(|| work.pop()) {
                    if node.record >= MAX_RECORD
                        || node.record == builder.meta.root_record
                        || builder.entry_of(node.record).is_some()
                    {
                        continue;
                    }
                    let Some(parent) = builder.entry_of(node.parent_record) else {
                        waiting.entry(node.parent_record).or_default().push(node);
                        continue;
                    };
                    if builder.flags[parent as usize] & (FLAG_DIRECTORY | FLAG_EXCLUDED)
                        != FLAG_DIRECTORY
                    {
                        continue;
                    }
                    let Some((_, dir_below)) =
                        builder.push_entry(&node, parent, below[parent as usize], &mut lower_scratch)
                    else {
                        continue;
                    };
                    below.push(dir_below);
                    if node.is_dir && !waiting.is_empty() {
                        if let Some(children) = waiting.remove(&node.record) {
                            work.extend(children);
                        }
                    }
                }
            }
        }
        builder.finish()
    }
}

#[inline]
fn lowercase_into<'a>(name: &'a str, scratch: &'a mut String) -> &'a str {
    if name.is_ascii() {
        if !name.bytes().any(|b| b.is_ascii_uppercase()) {
            return name;
        }
        scratch.clear();
        scratch.reserve(name.len());
        for byte in name.bytes() {
            scratch.push(byte.to_ascii_lowercase() as char);
        }
        return scratch.as_str();
    }
    scratch.clear();
    for ch in name.chars() {
        for lower in ch.to_lowercase() {
            scratch.push(lower);
        }
    }
    scratch.as_str()
}

fn name_hash(name: &str) -> u64 {
    const MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut hash = name.len() as u64;
    let (words, rest) = name.as_bytes().as_chunks::<8>();
    for &word in words {
        hash = (hash.rotate_left(26) ^ u64::from_le_bytes(word)).wrapping_mul(MULTIPLIER);
    }
    if !rest.is_empty() {
        let mut word = [0u8; 8];
        word[..rest.len()].copy_from_slice(rest);
        hash = (hash.rotate_left(26) ^ u64::from_le_bytes(word)).wrapping_mul(MULTIPLIER);
    }
    (hash ^ (hash >> 29)).wrapping_mul(MULTIPLIER)
}

fn slot_of(hash: u64, mask: usize) -> usize {
    (hash >> 32) as usize & mask
}
