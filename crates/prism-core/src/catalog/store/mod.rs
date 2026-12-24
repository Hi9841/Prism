//! File store: the truth of the file index while Prism runs.
//!
//! One `Segment` per volume, split into an immutable `Base` and a tiny mutable
//! `Delta` overlay:
//! - On startup (or right after a build saves), `Base` maps an immutable
//!   snapshot generation directly with `memmap2` so name pools, character masks,
//!   entry arrays, and sparse sorted MFT record tables live in file-backed pages
//!   with ~0 MiB of private heap RAM.
//! - Interning hash tables exist only transiently in `builder::SegmentBuilder`
//!   and are dropped immediately afterward.
//! - Live USN journal events write into the small in-memory `Delta` overlay;
//!   compaction or periodic save folds `Delta` back into a clean `Base`.
//! - No path text is stored: a result's path comes from the parent chain.
//!
//! Rules:
//! - An entry is reachable only through live ancestors. A removed folder is
//!   marked dead; its descendants stay until compaction drops them.
//! - A folder rename or move changes one entry; its children keep their parent
//!   index. Their places (depth and path length) come from the parent chain
//!   on demand, and compaction recomputes their penalties.
//! - An excluded folder is stored and a search finds it by name (with the
//!   penalty of noise), but it never gets children.

mod buf;
mod builder;
pub mod persist;
mod search;
mod upkeep;

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

pub(super) use self::buf::{Buf, TextBuf};
use self::builder::SegmentBuilder;
pub use self::persist::{active_snapshot_path, has_snapshot_in, SNAPSHOT_CURRENT_FILE, SNAPSHOT_FILE};
pub use self::search::{IndexCandidates, NameQuery};
use self::search::{char_mask, Closeness, Hit};
pub use self::upkeep::{FolderAt, ListChange, RecordState};
#[cfg(test)]
use super::search::name_score;
use super::search::{file_name_penalty, path_depth, path_penalty};

/// Entries that `compact` copies under one read lock.
const COMPACT_SLICE: usize = 1 << 18;
const MAX_SCAN_THREADS: usize = 8;
const MIN_ROWS_PER_THREAD: usize = 100_000;
const CANCEL_CHECK_INTERVAL: usize = 16_384;
/// Entries selected per result slot to cover entries rejected after disk checks.
const CANDIDATES_PER_RESULT: usize = 15;
const MIN_CANDIDATES: usize = 150;
/// Tombstones that start a compaction: 1/`COMPACT_SHARE` of entries, at least
/// `MIN_COMPACT_TOMBSTONES`.
const COMPACT_SHARE: usize = 8;
const MIN_COMPACT_TOMBSTONES: usize = 10_000;
/// Compacts automatically when live journal overrides grow large. A save merges
/// the overrides as well, for less: a compaction rebuilds the whole base in
/// private memory (about 100 MiB, 1-2 s of CPU). So this limit is only for a
/// burst that is faster than the saves. At this size the overlay takes about
/// 6 MiB and does not slow a search down (`index_mem_bench --delta`).
const MAX_DELTA_OVERRIDES: usize = 1 << 18;
/// Subsequence stage probes only the first four tokens.
const PROBE_TOKENS: usize = 4;

/// Every location penalty in `search::path_penalty` is a multiple of this.
const PENALTY_STEP: i32 = 50;
const FLAG_DIRECTORY: u16 = 1 << 15;
const FLAG_DEAD: u16 = 1 << 14;
const FLAG_EXCLUDED: u16 = 1 << 13;
/// Volume root entry: always entry 0 of its segment.
const FLAG_ROOT: u16 = 1 << 12;
const FLAG_PENALTY_MASK: u16 = 0xff;
/// A hit's places are not computed yet.
const NO_PLACES: u32 = u32::MAX;
/// Sentinel for "no entry" and "no name".
pub(super) const NONE: u32 = u32::MAX;
/// High bit of `display`. Set: low 31 bits index a case variant. Clear: value
/// is a lowercase name index equal to the exact-case name.
pub(super) const VARIANT_TAG: u32 = 1 << 31;
/// Length-bucket offset table size: exact byte lengths `0..=255` plus `>= 256`.
pub(super) const LEN_BUCKETS: usize = 257;
const ROOT_ENTRY: u32 = 0;
/// Record numbers from this value on are ignored (all indexed records fit in `u32`).
const MAX_RECORD: u64 = 1 << 27;
/// Longest parent chain followed before assuming a cycle.
const MAX_DEPTH: usize = 4096;
/// Hash table load factor limit (5/8) for transient build/compact tables.
const TABLE_LOAD_NUMERATOR: usize = 5;
const TABLE_LOAD_DENOMINATOR: usize = 8;
const MIN_TABLE_SLOTS: usize = 1 << 10;

/// Typo pass (FFF's frizbee matcher) threshold.
const MIN_TYPO_QUERY_CHARS: usize = 3;
/// Chunk pointers per name: 768 bytes (NTFS names are <= 765 UTF-8 bytes).
const TYPO_MAX_CHUNKS: usize = 48;
const CLOSE_TYPO_SCORE: i32 = 1_500;
const CLOSE_EDIT_STEP: i32 = 1_000;
const MAX_TYPO_HITS: usize = 5;
const TYPO_FAR: usize = 3;

pub type VolumeSlot = u16;

/// Low 48 bits of an FRN: the MFT record number.
pub const RECORD_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Splits an FRN into (record number, sequence number).
pub fn split_frn(frn: u64) -> (u64, u16) {
    (frn & RECORD_MASK, (frn >> 48) as u16)
}

/// Joins a record number and a sequence number into an FRN.
pub fn make_frn(record: u64, seq: u16) -> u64 {
    (record & RECORD_MASK) | ((seq as u64) << 48)
}

/// One file or folder as a source reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsNode {
    pub record: u64,
    pub seq: u16,
    pub parent_record: u64,
    pub name: String,
    pub is_dir: bool,
    pub excluded: bool,
    pub link: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FsChange {
    Upsert(FsNode),
    Remove { record: u64, seq: u16 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeBackend {
    Journal,
    Walk,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeMeta {
    pub volume_id: String,
    /// Mount path with a trailing backslash, for example `C:\`.
    pub mount_path: String,
    pub root_record: u64,
    pub backend: VolumeBackend,
    pub journal_id: u64,
    pub next_usn: i64,
    pub exclusions: u64,
}

/// What `FileStore::compact` did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Compaction {
    pub dropped: usize,
    pub kept: usize,
    pub build: Duration,
    pub locked: Duration,
}

// ---------------------------------------------------------------------------
// Immutable Base + small mutable Delta
// ---------------------------------------------------------------------------

/// Immutable base arrays of a segment (mapped from snapshot or built in memory).
/// Unique lowercase names are sorted strictly ascending by `(byte_len, lex)`.
pub(super) struct Base {
    /// Start index in `names_*` of names with byte length `>= L` (for `L` in `0..=256`).
    pub(super) len_offsets: [u32; LEN_BUCKETS],
    pub(super) names_text: TextBuf,
    pub(super) names_ends: Buf<u32>,
    pub(super) names_masks: Buf<u32>,
    pub(super) names_heads: Buf<u32>,
    pub(super) variants_text: TextBuf,
    pub(super) variants_ends: Buf<u32>,
    pub(super) variants_lower: Buf<u32>,
    pub(super) parent: Buf<u32>,
    pub(super) display: Buf<u32>,
    pub(super) flags: Buf<u16>,
    pub(super) seq: Buf<u16>,
    pub(super) next: Buf<u32>,
    /// Sorted ascending MFT record numbers.
    pub(super) record_keys: Buf<u32>,
    /// Entry index corresponding to each key in `record_keys`.
    pub(super) record_vals: Buf<u32>,
}

impl Base {
    fn heap_bytes(&self) -> usize {
        self.names_text.heap_bytes()
            + self.names_ends.heap_bytes()
            + self.names_masks.heap_bytes()
            + self.names_heads.heap_bytes()
            + self.variants_text.heap_bytes()
            + self.variants_ends.heap_bytes()
            + self.variants_lower.heap_bytes()
            + self.parent.heap_bytes()
            + self.display.heap_bytes()
            + self.flags.heap_bytes()
            + self.seq.heap_bytes()
            + self.next.heap_bytes()
            + self.record_keys.heap_bytes()
            + self.record_vals.heap_bytes()
    }

    fn mapped_bytes(&self) -> usize {
        self.names_text.mapped_bytes()
            + self.names_ends.mapped_bytes()
            + self.names_masks.mapped_bytes()
            + self.names_heads.mapped_bytes()
            + self.variants_text.mapped_bytes()
            + self.variants_ends.mapped_bytes()
            + self.variants_lower.mapped_bytes()
            + self.parent.mapped_bytes()
            + self.display.mapped_bytes()
            + self.flags.mapped_bytes()
            + self.seq.mapped_bytes()
            + self.next.mapped_bytes()
            + self.record_keys.mapped_bytes()
            + self.record_vals.mapped_bytes()
    }

    #[inline]
    pub(super) fn name_str(&self, name: usize) -> &str {
        let ends = self.names_ends.as_slice();
        let Some(&end) = ends.get(name) else {
            return "";
        };
        let start = if name == 0 { 0 } else { ends[name - 1] as usize };
        self.names_text.slice(start, end as usize)
    }

    #[inline]
    pub(super) fn name_len(&self, name: usize) -> usize {
        let ends = self.names_ends.as_slice();
        let Some(&end) = ends.get(name) else {
            return 0;
        };
        let start = if name == 0 { 0 } else { ends[name - 1] as usize };
        (end as usize).saturating_sub(start)
    }

    #[inline]
    fn variant_str(&self, variant: usize) -> &str {
        let ends = self.variants_ends.as_slice();
        let Some(&end) = ends.get(variant) else {
            return "";
        };
        let start = if variant == 0 { 0 } else { ends[variant - 1] as usize };
        self.variants_text.slice(start, end as usize)
    }

    /// Binary search for an exact lowercase name in the sorted `Base` pool.
    fn find_name(&self, lower: &str) -> Option<u32> {
        let len = lower.len();
        let total = self.names_ends.len();
        let mut lo = (self.len_offsets[len.min(256)] as usize).min(total);
        let mut hi = if len < 256 {
            (self.len_offsets[len + 1] as usize).min(total)
        } else {
            total
        };
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let mid_str = self.name_str(mid);
            let ord = if len < 256 {
                mid_str.cmp(lower)
            } else {
                mid_str.len().cmp(&len).then_with(|| mid_str.cmp(lower))
            };
            match ord {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(mid as u32),
            }
        }
        None
    }
}

/// Small in-memory delta overlay for USN journal mutations on top of an
/// immutable `Base`. Allocates zero bytes until the first live mutation.
#[derive(Default)]
pub(super) struct Delta {
    pub(super) names_text: String,
    pub(super) names_ends: Vec<u32>,
    pub(super) names_masks: Vec<u32>,
    pub(super) names_heads: Vec<u32>,
    names_map: HashMap<String, u32>,

    pub(super) variants_text: String,
    pub(super) variants_ends: Vec<u32>,
    pub(super) variants_lower: Vec<u32>,
    variants_map: HashMap<String, u32>,

    parent: Vec<u32>,
    display: Vec<u32>,
    flags: Vec<u16>,
    seq: Vec<u16>,
    next: Vec<u32>,

    head_overrides: HashMap<u32, u32>,
    parent_overrides: HashMap<u32, u32>,
    display_overrides: HashMap<u32, u32>,
    flags_overrides: HashMap<u32, u16>,
    next_overrides: HashMap<u32, u32>,
    record_overrides: HashMap<u32, u32>,
}

impl Delta {
    fn is_empty(&self) -> bool {
        self.parent.is_empty()
            && self.names_ends.is_empty()
            && self.variants_ends.is_empty()
            && self.head_overrides.is_empty()
            && self.parent_overrides.is_empty()
            && self.display_overrides.is_empty()
            && self.flags_overrides.is_empty()
            && self.next_overrides.is_empty()
            && self.record_overrides.is_empty()
    }

    fn override_count(&self) -> usize {
        self.head_overrides.len()
            + self.parent_overrides.len()
            + self.display_overrides.len()
            + self.flags_overrides.len()
            + self.next_overrides.len()
            + self.record_overrides.len()
    }

    fn heap_bytes(&self) -> usize {
        fn of<T>(v: &Vec<T>) -> usize {
            v.capacity() * std::mem::size_of::<T>()
        }
        fn map_of<K, V>(m: &HashMap<K, V>) -> usize {
            m.capacity() * (std::mem::size_of::<K>() + std::mem::size_of::<V>() + 1)
        }
        self.names_text.capacity()
            + of(&self.names_ends)
            + of(&self.names_masks)
            + of(&self.names_heads)
            + map_of(&self.names_map)
            + self.variants_text.capacity()
            + of(&self.variants_ends)
            + of(&self.variants_lower)
            + map_of(&self.variants_map)
            + of(&self.parent)
            + of(&self.display)
            + of(&self.flags)
            + of(&self.seq)
            + of(&self.next)
            + map_of(&self.head_overrides)
            + map_of(&self.parent_overrides)
            + map_of(&self.display_overrides)
            + map_of(&self.flags_overrides)
            + map_of(&self.next_overrides)
            + map_of(&self.record_overrides)
    }

    #[inline]
    pub(super) fn name_str(&self, local: usize) -> &str {
        let Some(&end) = self.names_ends.get(local) else {
            return "";
        };
        let start = if local == 0 { 0 } else { self.names_ends[local - 1] as usize };
        self.names_text.get(start..end as usize).unwrap_or("")
    }

    #[inline]
    pub(super) fn name_len(&self, local: usize) -> usize {
        let Some(&end) = self.names_ends.get(local) else {
            return 0;
        };
        let start = if local == 0 { 0 } else { self.names_ends[local - 1] as usize };
        (end as usize).saturating_sub(start)
    }

    #[inline]
    fn variant_str(&self, local: usize) -> &str {
        let Some(&end) = self.variants_ends.get(local) else {
            return "";
        };
        let start = if local == 0 { 0 } else { self.variants_ends[local - 1] as usize };
        self.variants_text.get(start..end as usize).unwrap_or("")
    }
}

// ---------------------------------------------------------------------------
// Segment
// ---------------------------------------------------------------------------

/// The entries of one volume: immutable `Base` (mapped or owned) + tiny `Delta`.
pub(super) struct Segment {
    pub(super) id: u64,
    pub(super) slot: VolumeSlot,
    pub(super) meta: VolumeMeta,
    root_path: String,
    root_places: u32,
    base: Base,
    delta: Delta,
    pub(super) deleted: usize,
    /// True when every entry in `1..entries` is guaranteed to have a live,
    /// non-excluded, acyclic ancestor chain to root.
    pub(super) all_ancestors_live: bool,
    hidden_seen: AtomicUsize,
    log: Option<Vec<FsChange>>,
    /// Changes since a running `save_and_map_in` took its snapshot of this
    /// segment. They are replayed on the mapped copy before it goes live.
    save_log: Option<Vec<FsChange>>,
}

fn root_places_of(root_path: &str) -> u32 {
    let depth = path_depth(root_path).min(0xffff) as u32;
    let length = root_path.len().min(0xffff) as u32;
    depth << 16 | length
}

impl Segment {
    pub(super) fn base_ref(&self) -> &Base {
        &self.base
    }

    pub(super) fn delta_ref(&self) -> &Delta {
        &self.delta
    }

    pub(super) fn delta_is_empty(&self) -> bool {
        self.delta.is_empty()
    }

    /// Creates a segment from a validated (or fast-mapped) `Base`.
    pub(super) fn from_base(
        id: u64,
        meta: VolumeMeta,
        base: Base,
        verify: bool,
    ) -> Result<Self, String> {
        let entries = base.parent.len();
        // O(1) structural invariants run in every mode (including `load_fast`).
        if entries == 0
            || [base.display.len(), base.flags.len(), base.seq.len(), base.next.len()]
                .iter()
                .any(|&length| length != entries)
        {
            return Err("the entry arrays differ in length".into());
        }
        if entries >= NONE as usize {
            return Err("too many entries".into());
        }
        let name_count = base.names_ends.len();
        if base.names_masks.len() != name_count {
            return Err("the name masks differ in length".into());
        }
        if base.names_heads.len() != name_count {
            return Err("the name heads differ in length".into());
        }
        let variant_count = base.variants_ends.len();
        if base.variants_lower.len() != variant_count {
            return Err("the variants differ in length".into());
        }
        if base.record_keys.len() != base.record_vals.len() {
            return Err("the record arrays differ in length".into());
        }
        if base.len_offsets[0] != 0
            || base.len_offsets.windows(2).any(|w| w[0] > w[1])
            || base.len_offsets[LEN_BUCKETS - 1] as usize > name_count
        {
            return Err("the length offset table is invalid".into());
        }
        if verify {
            let check_text = |text: &str, ends: &[u32]| -> Result<(), String> {
                let mut previous = 0u32;
                for &end in ends {
                    if end < previous
                        || end as usize > text.len()
                        || !text.is_char_boundary(end as usize)
                    {
                        return Err("a name range is wrong".into());
                    }
                    previous = end;
                }
                Ok(())
            };
            let names_ends = base.names_ends.as_slice();
            let names_text = base.names_text.as_str();
            check_text(names_text, names_ends)?;
            if names_ends.last().map_or(0, |&end| end as usize) != base.names_text.len() {
                return Err("the name text has a tail".into());
            }
            let mut prev_str: Option<&str> = None;
            for l in 0..LEN_BUCKETS {
                let start = base.len_offsets[l] as usize;
                let end = if l < 256 {
                    base.len_offsets[l + 1] as usize
                } else {
                    name_count
                };
                for idx in start..end {
                    let s_start = if idx == 0 { 0 } else { names_ends[idx - 1] as usize };
                    let s = &names_text[s_start..names_ends[idx] as usize];
                    let ok_len = if l < 256 { s.len() == l } else { s.len() >= 256 };
                    if !ok_len {
                        return Err("the length offset table does not match name lengths".into());
                    }
                    if let Some(prev) = prev_str {
                        if prev.len().cmp(&s.len()).then_with(|| prev.cmp(s)) != Ordering::Less {
                            return Err("the name pool is not sorted".into());
                        }
                    }
                    prev_str = Some(s);
                }
            }
            let variants_ends = base.variants_ends.as_slice();
            check_text(base.variants_text.as_str(), variants_ends)?;
            if variants_ends.last().map_or(0, |&end| end as usize) != base.variants_text.len() {
                return Err("the variant text has a tail".into());
            }
            let wrong = |what: &str| Err(format!("{what} points outside its array"));
            if base.names_heads.as_slice().iter().any(|&h| h != NONE && h as usize >= entries) {
                return wrong("a name head");
            }
            if base.variants_lower.as_slice().iter().any(|&l| l as usize >= name_count) {
                return wrong("a case variant");
            }
            if base.parent.as_slice().iter().any(|&p| p != NONE && p as usize >= entries) {
                return wrong("a parent");
            }
            let named = |d: u32| {
                if d & VARIANT_TAG == 0 {
                    (d as usize) < name_count
                } else {
                    ((d & !VARIANT_TAG) as usize) < variant_count
                }
            };
            let display = base.display.as_slice();
            if display[0] != NONE || !display.iter().skip(1).all(|&d| named(d)) {
                return wrong("an entry's name");
            }
            if base.next.as_slice().iter().any(|&n| n != NONE && n as usize >= entries) {
                return wrong("a chain link");
            }
            let keys = base.record_keys.as_slice();
            let vals = base.record_vals.as_slice();
            let mut prev_key: Option<u32> = None;
            for (&k, &v) in keys.iter().zip(vals.iter()) {
                if u64::from(k) >= MAX_RECORD || prev_key.is_some_and(|p| k <= p) {
                    return Err("the record keys are invalid".into());
                }
                if v as usize >= entries {
                    return wrong("a record");
                }
                prev_key = Some(k);
            }
            let flags = base.flags.as_slice();
            if flags[0] & FLAG_ROOT == 0 || flags[1..].iter().any(|&f| f & FLAG_ROOT != 0) {
                return Err("the root entry is wrong".into());
            }
            if meta.root_record < MAX_RECORD {
                let root_ok = keys
                    .binary_search(&(meta.root_record as u32))
                    .ok()
                    .is_some_and(|pos| vals[pos] == ROOT_ENTRY);
                if !root_ok {
                    return Err("the root record does not point to the root entry".into());
                }
            }
        }
        let deleted = if verify {
            base.flags.as_slice().iter().filter(|&&f| f & FLAG_DEAD != 0).count()
        } else {
            0
        };
        let all_ancestors_live = if verify {
            let parents = base.parent.as_slice();
            let flags = base.flags.as_slice();
            deleted == 0
                && (1..entries).all(|entry| {
                    let p = parents[entry];
                    (p as usize) < entry && flags[p as usize] & (FLAG_DEAD | FLAG_EXCLUDED) == 0
                })
        } else {
            false
        };
        let root_path = meta.mount_path.trim_end_matches('\\').to_string();
        let root_places = root_places_of(&root_path);
        Ok(Self {
            id,
            slot: 0,
            meta,
            root_path,
            root_places,
            base,
            delta: Delta::default(),
            deleted,
            all_ancestors_live,
            hidden_seen: AtomicUsize::new(0),
            log: None,
            save_log: None,
        })
    }

    #[inline]
    pub(super) fn entries(&self) -> usize {
        self.base.parent.len() + self.delta.parent.len()
    }

    #[inline]
    pub(super) fn name_count(&self) -> usize {
        self.base.names_ends.len() + self.delta.names_ends.len()
    }

    #[inline]
    pub(super) fn variant_count(&self) -> usize {
        self.base.variants_ends.len() + self.delta.variants_ends.len()
    }

    fn heap_bytes(&self) -> usize {
        self.base.heap_bytes() + self.delta.heap_bytes()
    }

    fn mapped_bytes(&self) -> usize {
        self.base.mapped_bytes()
    }

    pub(super) fn live(&self) -> u64 {
        (self.entries() - 1).saturating_sub(self.deleted) as u64
    }

    fn has_many_tombstones(&self) -> bool {
        self.deleted + self.hidden_seen.load(AtomicOrdering::Relaxed)
            > (self.entries() / COMPACT_SHARE).max(MIN_COMPACT_TOMBSTONES)
            || self.delta.override_count() > MAX_DELTA_OVERRIDES
    }

    // --- Bounds-checked accessors bridging Base and Delta ---

    #[inline]
    pub(super) fn name_str(&self, name: usize) -> &str {
        let base_n = self.base.names_ends.len();
        if name < base_n {
            self.base.name_str(name)
        } else {
            self.delta.name_str(name - base_n)
        }
    }

    #[inline]
    fn name_len(&self, name: usize) -> usize {
        let base_n = self.base.names_ends.len();
        if name < base_n {
            self.base.name_len(name)
        } else {
            self.delta.name_len(name - base_n)
        }
    }

    #[inline]
    pub(super) fn name_mask(&self, name: usize) -> u32 {
        let base_n = self.base.names_ends.len();
        if name < base_n {
            self.base.names_masks.as_slice().get(name).copied().unwrap_or(0)
        } else {
            self.delta.names_masks.get(name - base_n).copied().unwrap_or(0)
        }
    }

    #[inline]
    pub(super) fn name_head(&self, name: usize) -> u32 {
        let base_n = self.base.names_ends.len();
        if name < base_n {
            if !self.delta.head_overrides.is_empty() {
                if let Some(&head) = self.delta.head_overrides.get(&(name as u32)) {
                    return head;
                }
            }
            self.base.names_heads.as_slice().get(name).copied().unwrap_or(NONE)
        } else {
            self.delta.names_heads.get(name - base_n).copied().unwrap_or(NONE)
        }
    }

    #[inline]
    fn set_name_head(&mut self, name: usize, head: u32) {
        let base_n = self.base.names_ends.len();
        if name < base_n {
            self.delta.head_overrides.insert(name as u32, head);
        } else if let Some(slot) = self.delta.names_heads.get_mut(name - base_n) {
            *slot = head;
        }
    }

    #[inline]
    fn variant_str(&self, variant: usize) -> &str {
        let base_v = self.base.variants_ends.len();
        if variant < base_v {
            self.base.variant_str(variant)
        } else {
            self.delta.variant_str(variant - base_v)
        }
    }

    #[inline]
    fn variant_lower(&self, variant: usize) -> u32 {
        let base_v = self.base.variants_ends.len();
        if variant < base_v {
            self.base.variants_lower.as_slice().get(variant).copied().unwrap_or(NONE)
        } else {
            self.delta.variants_lower.get(variant - base_v).copied().unwrap_or(NONE)
        }
    }

    #[inline]
    pub(super) fn parent_of(&self, entry: usize) -> u32 {
        let base_e = self.base.parent.len();
        if entry < base_e {
            if !self.delta.parent_overrides.is_empty() {
                if let Some(&v) = self.delta.parent_overrides.get(&(entry as u32)) {
                    return v;
                }
            }
            self.base.parent.as_slice().get(entry).copied().unwrap_or(NONE)
        } else {
            self.delta.parent.get(entry - base_e).copied().unwrap_or(NONE)
        }
    }

    #[inline]
    fn set_parent(&mut self, entry: usize, value: u32) {
        let base_e = self.base.parent.len();
        if entry < base_e {
            self.delta.parent_overrides.insert(entry as u32, value);
        } else if let Some(slot) = self.delta.parent.get_mut(entry - base_e) {
            *slot = value;
        }
    }

    #[inline]
    pub(super) fn display_of(&self, entry: usize) -> u32 {
        let base_e = self.base.display.len();
        if entry < base_e {
            if !self.delta.display_overrides.is_empty() {
                if let Some(&v) = self.delta.display_overrides.get(&(entry as u32)) {
                    return v;
                }
            }
            self.base.display.as_slice().get(entry).copied().unwrap_or(NONE)
        } else {
            self.delta.display.get(entry - base_e).copied().unwrap_or(NONE)
        }
    }

    #[inline]
    fn set_display(&mut self, entry: usize, value: u32) {
        let base_e = self.base.display.len();
        if entry < base_e {
            self.delta.display_overrides.insert(entry as u32, value);
        } else if let Some(slot) = self.delta.display.get_mut(entry - base_e) {
            *slot = value;
        }
    }

    #[inline]
    pub(super) fn flags_of(&self, entry: usize) -> u16 {
        let base_e = self.base.flags.len();
        if entry < base_e {
            if !self.delta.flags_overrides.is_empty() {
                if let Some(&v) = self.delta.flags_overrides.get(&(entry as u32)) {
                    return v;
                }
            }
            self.base.flags.as_slice().get(entry).copied().unwrap_or(FLAG_DEAD)
        } else {
            self.delta.flags.get(entry - base_e).copied().unwrap_or(FLAG_DEAD)
        }
    }

    #[inline]
    fn set_flags(&mut self, entry: usize, value: u16) {
        let base_e = self.base.flags.len();
        if entry < base_e {
            self.delta.flags_overrides.insert(entry as u32, value);
        } else if let Some(slot) = self.delta.flags.get_mut(entry - base_e) {
            *slot = value;
        }
    }

    #[inline]
    pub(super) fn seq_of(&self, entry: usize) -> u16 {
        let base_e = self.base.seq.len();
        if entry < base_e {
            self.base.seq.as_slice().get(entry).copied().unwrap_or(0)
        } else {
            self.delta.seq.get(entry - base_e).copied().unwrap_or(0)
        }
    }

    #[inline]
    pub(super) fn next_of(&self, entry: usize) -> u32 {
        let base_e = self.base.next.len();
        if entry < base_e {
            if !self.delta.next_overrides.is_empty() {
                if let Some(&v) = self.delta.next_overrides.get(&(entry as u32)) {
                    return v;
                }
            }
            self.base.next.as_slice().get(entry).copied().unwrap_or(NONE)
        } else {
            self.delta.next.get(entry - base_e).copied().unwrap_or(NONE)
        }
    }

    #[inline]
    fn set_next(&mut self, entry: usize, value: u32) {
        let base_e = self.base.next.len();
        if entry < base_e {
            self.delta.next_overrides.insert(entry as u32, value);
        } else if let Some(slot) = self.delta.next.get_mut(entry - base_e) {
            *slot = value;
        }
    }

    fn entry_of(&self, record: u64) -> Option<u32> {
        if record >= MAX_RECORD {
            return None;
        }
        let key = record as u32;
        if !self.delta.record_overrides.is_empty() {
            if let Some(&entry) = self.delta.record_overrides.get(&key) {
                return (entry != NONE && (entry as usize) < self.entries()).then_some(entry);
            }
        }
        let pos = self.base.record_keys.as_slice().binary_search(&key).ok()?;
        let entry = self.base.record_vals.as_slice().get(pos).copied()?;
        (entry != NONE && (entry as usize) < self.entries()).then_some(entry)
    }

    fn set_record(&mut self, record: u64, entry: u32) {
        if record < MAX_RECORD {
            self.delta.record_overrides.insert(record as u32, entry);
        }
    }

    /// Merges sorted base records with `delta.record_overrides` for streaming snapshot writes.
    pub(super) fn merged_records(&self) -> (Vec<u32>, Vec<u32>) {
        let base_keys = self.base.record_keys.as_slice();
        let base_vals = self.base.record_vals.as_slice();
        let mut overrides: Vec<(u32, u32)> = self
            .delta
            .record_overrides
            .iter()
            .map(|(&k, &v)| (k, v))
            .collect();
        overrides.sort_unstable_by_key(|&(k, _)| k);
        let cap = base_keys.len() + overrides.len();
        let mut keys = Vec::with_capacity(cap);
        let mut vals = Vec::with_capacity(cap);
        let (mut bi, mut oi) = (0usize, 0usize);
        while bi < base_keys.len() && oi < overrides.len() {
            let bk = base_keys[bi];
            let (ok, ov) = overrides[oi];
            match bk.cmp(&ok) {
                Ordering::Less => {
                    if base_vals[bi] != NONE {
                        keys.push(bk);
                        vals.push(base_vals[bi]);
                    }
                    bi += 1;
                }
                Ordering::Equal => {
                    if ov != NONE {
                        keys.push(ok);
                        vals.push(ov);
                    }
                    bi += 1;
                    oi += 1;
                }
                Ordering::Greater => {
                    if ov != NONE {
                        keys.push(ok);
                        vals.push(ov);
                    }
                    oi += 1;
                }
            }
        }
        while bi < base_keys.len() {
            if base_vals[bi] != NONE {
                keys.push(base_keys[bi]);
                vals.push(base_vals[bi]);
            }
            bi += 1;
        }
        while oi < overrides.len() {
            let (ok, ov) = overrides[oi];
            if ov != NONE {
                keys.push(ok);
                vals.push(ov);
            }
            oi += 1;
        }
        (keys, vals)
    }

    fn display_name(&self, entry: usize) -> &str {
        let display = self.display_of(entry);
        if display == NONE {
            return "";
        }
        if display & VARIANT_TAG == 0 {
            self.name_str(display as usize)
        } else {
            self.variant_str((display & !VARIANT_TAG) as usize)
        }
    }

    fn display_len(&self, entry: usize) -> usize {
        let display = self.display_of(entry);
        if display == NONE {
            return 0;
        }
        if display & VARIANT_TAG == 0 {
            self.name_len(display as usize)
        } else {
            self.variant_str((display & !VARIANT_TAG) as usize).len()
        }
    }

    fn lower_of(&self, entry: usize) -> u32 {
        self.lower_of_display(self.display_of(entry))
    }

    fn lower_of_display(&self, display: u32) -> u32 {
        if display == NONE {
            return NONE;
        }
        if display & VARIANT_TAG == 0 {
            display
        } else {
            self.variant_lower((display & !VARIANT_TAG) as usize)
        }
    }

    fn chain_alive(&self, mut entry: u32) -> bool {
        let total = self.entries();
        for _ in 0..MAX_DEPTH {
            if entry as usize >= total {
                return false;
            }
            let flags = self.flags_of(entry as usize);
            if flags & (FLAG_DEAD | FLAG_EXCLUDED) != 0 {
                return false;
            }
            if flags & FLAG_ROOT != 0 {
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
    fn parent_alive(&self, entry: usize) -> bool {
        if self.all_ancestors_live {
            return true;
        }
        let parent = self.parent_of(entry);
        parent != NONE && self.chain_alive(parent)
    }

    fn accepts(&self, entry: u32) -> bool {
        self.flags_of(entry as usize) & FLAG_DIRECTORY != 0 && self.chain_alive(entry)
    }

    fn descends_from(&self, mut from: u32, ancestor: u32) -> bool {
        let total = self.entries();
        for _ in 0..MAX_DEPTH {
            if from == ancestor {
                return true;
            }
            if from as usize >= total {
                return false;
            }
            from = self.parent_of(from as usize);
            if from == NONE {
                return false;
            }
        }
        true
    }

    fn path_of(&self, entry: u32) -> String {
        let total = self.entries();
        let mut chain: Vec<u32> = Vec::with_capacity(16);
        let mut current = entry;
        while current != NONE && (current as usize) < total && chain.len() < MAX_DEPTH {
            if self.flags_of(current as usize) & FLAG_ROOT != 0 {
                break;
            }
            chain.push(current);
            current = self.parent_of(current as usize);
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

    fn below_of(&self, dir: u32) -> u8 {
        let mut path = self.path_of(dir);
        path.push('\\');
        (path_penalty(&path, "") / PENALTY_STEP) as u8
    }

    pub(super) fn entry_flags(parent_below: u8, node: &FsNode, lower: &str) -> u16 {
        let penalty = (i32::from(parent_below) * PENALTY_STEP).max(file_name_penalty(lower));
        let mut flags = (penalty / PENALTY_STEP) as u16 & FLAG_PENALTY_MASK;
        if node.is_dir {
            flags |= FLAG_DIRECTORY;
            if node.excluded {
                flags |= FLAG_EXCLUDED;
            }
        }
        flags
    }

    pub(super) fn places_of(&self, entry: u32) -> u32 {
        let total = self.entries();
        let mut depth = 0u32;
        let mut length = 0u32;
        let mut current = entry;
        let mut base = 0;
        for _ in 0..MAX_DEPTH {
            if current == NONE || current as usize >= total {
                break;
            }
            if self.flags_of(current as usize) & FLAG_ROOT != 0 {
                base = self.root_places;
                break;
            }
            depth += 1;
            length += 1 + self.display_len(current as usize) as u32;
            current = self.parent_of(current as usize);
        }
        let depth = ((base >> 16) + depth).min(0xffff);
        let length = ((base & 0xffff) + length).min(0xffff);
        depth << 16 | length
    }

    /// Interns a name into the sorted base (by binary search) or the small
    /// delta pool (no resident base hash tables).
    fn intern_delta_name(&mut self, name: &str, lower: &str) -> Option<(u32, u32)> {
        let base_names = self.base.names_ends.len();
        let lower_number = if let Some(existing) = self.base.find_name(lower) {
            existing
        } else if let Some(&existing) = self.delta.names_map.get(lower) {
            existing
        } else {
            let _ = u32::try_from(
                self.base.names_text.len() + self.delta.names_text.len() + lower.len(),
            )
            .ok()?;
            let local_end = u32::try_from(self.delta.names_text.len() + lower.len()).ok()?;
            let number = u32::try_from(base_names + self.delta.names_ends.len())
                .ok()
                .filter(|&n| n < VARIANT_TAG)?;
            self.delta.names_text.push_str(lower);
            self.delta.names_ends.push(local_end);
            self.delta.names_masks.push(char_mask(lower));
            self.delta.names_heads.push(NONE);
            self.delta.names_map.insert(lower.to_owned(), number);
            number
        };
        if lower == name {
            return Some((lower_number, lower_number));
        }
        let base_variants = self.base.variants_ends.len();
        let variant = if let Some(&existing) = self.delta.variants_map.get(name) {
            existing
        } else {
            let _ = u32::try_from(
                self.base.variants_text.len() + self.delta.variants_text.len() + name.len(),
            )
            .ok()?;
            let local_end = u32::try_from(self.delta.variants_text.len() + name.len()).ok()?;
            let number = u32::try_from(base_variants + self.delta.variants_ends.len())
                .ok()
                .filter(|&n| n < VARIANT_TAG)?;
            self.delta.variants_text.push_str(name);
            self.delta.variants_ends.push(local_end);
            self.delta.variants_lower.push(lower_number);
            self.delta.variants_map.insert(name.to_owned(), number);
            number
        };
        Some((VARIANT_TAG | variant, lower_number))
    }

    fn push_entry(&mut self, node: &FsNode, parent: u32, parent_below: u8) -> Option<u32> {
        let index = u32::try_from(self.entries()).ok().filter(|&i| i != NONE)?;
        let lower = node.name.to_lowercase();
        let (display, lower_number) = self.intern_delta_name(&node.name, &lower)?;
        let flags = Self::entry_flags(parent_below, node, &lower);
        self.delta.parent.push(parent);
        self.delta.display.push(display);
        self.delta.flags.push(flags);
        self.delta.seq.push(node.seq);
        self.delta.next.push(NONE);
        self.link(lower_number, index);
        self.set_record(node.record, index);
        Some(index)
    }

    fn link(&mut self, name: u32, entry: u32) {
        let head = self.name_head(name as usize);
        self.set_next(entry as usize, head);
        self.set_name_head(name as usize, entry);
    }

    fn unlink(&mut self, name: u32, entry: u32) {
        if name == NONE {
            return;
        }
        let head = self.name_head(name as usize);
        if head == entry {
            let next = self.next_of(entry as usize);
            self.set_name_head(name as usize, next);
            return;
        }
        let total = self.entries();
        let mut current = head;
        let mut steps = 0usize;
        while current != NONE && steps < total {
            steps += 1;
            if current as usize >= total {
                return;
            }
            let following = self.next_of(current as usize);
            if following == entry {
                let after = self.next_of(entry as usize);
                self.set_next(current as usize, after);
                return;
            }
            current = following;
        }
    }

    fn kill(&mut self, entry: u32) -> bool {
        let flags = self.flags_of(entry as usize);
        if flags & (FLAG_DEAD | FLAG_ROOT) == 0 {
            self.set_flags(entry as usize, flags | FLAG_DEAD);
            self.deleted += 1;
            self.all_ancestors_live = false;
            true
        } else {
            false
        }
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
        let parent = self
            .entry_of(node.parent_record)
            .filter(|&parent| node.parent_record != node.record && self.accepts(parent));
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
            Some(entry) => {
                self.kill(entry);
                self.insert(node, parent);
                true
            }
            None => {
                self.insert(node, parent);
                true
            }
        }
    }

    fn insert(&mut self, node: &FsNode, parent: u32) {
        let below = self.below_of(parent);
        self.push_entry(node, parent, below);
    }

    fn update_in_place(&mut self, entry: u32, node: &FsNode, parent: u32) -> bool {
        let index = entry as usize;
        let old_flags = self.flags_of(index);
        let was_dead = old_flags & FLAG_DEAD != 0;
        let excluded = node.is_dir && node.excluded;
        let same_name = self.display_name(index) == node.name;
        if !was_dead
            && same_name
            && self.parent_of(index) == parent
            && (old_flags & FLAG_EXCLUDED != 0) == excluded
        {
            return false;
        }
        if node.is_dir && self.parent_of(index) != parent && self.descends_from(parent, entry) {
            return self.kill(entry);
        }
        let lower = node.name.to_lowercase();
        let (display, lower_number) = if same_name {
            let d = self.display_of(index);
            (d, self.lower_of_display(d))
        } else {
            match self.intern_delta_name(&node.name, &lower) {
                Some(pair) => pair,
                None => {
                    self.kill(entry);
                    return true;
                }
            }
        };
        let old_lower = self.lower_of(index);
        if old_lower != lower_number {
            self.unlink(old_lower, entry);
            self.link(lower_number, entry);
        }
        let below = self.below_of(parent);
        let flags = Self::entry_flags(below, node, &lower);
        self.set_display(index, display);
        self.set_parent(index, parent);
        self.set_flags(index, flags);
        if excluded || parent as usize >= index {
            self.all_ancestors_live = false;
        }
        if was_dead {
            self.deleted = self.deleted.saturating_sub(1);
        }
        true
    }
}

// ---------------------------------------------------------------------------
// FileStore
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Inner {
    segs: Vec<Option<Segment>>,
    /// Snapshot file currently memory-mapped by segments in this store, if any.
    mapped_path: Option<PathBuf>,
}

impl Inner {
    fn segment(&self, slot: VolumeSlot) -> Option<&Segment> {
        self.segs.get(usize::from(slot))?.as_ref()
    }

    fn segment_mut(&mut self, slot: VolumeSlot) -> Option<&mut Segment> {
        self.segs.get_mut(usize::from(slot))?.as_mut()
    }

    fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.segs.iter().flatten()
    }

    fn seg(&self, slot: VolumeSlot) -> &Segment {
        self.segment(slot).expect("a hit's segment is in the store")
    }
}

pub struct FileStore {
    inner: RwLock<Inner>,
    next_id: AtomicU64,
    dirty: AtomicBool,
    /// Incremented on every mutation so streaming saves can detect concurrent writes.
    mutation_seq: AtomicU64,
    /// Held for a whole `save_and_map_in`: `save_log` belongs to one save.
    saving: Mutex<()>,
}

impl Default for FileStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Sizes rayon's pool, which only the store uses. Its default is one thread for
/// each core (32 on the owner's PC). A search uses at most `MAX_SCAN_THREADS`,
/// and each call wakes the others to look for work that is not there.
fn size_thread_pool() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let threads = std::thread::available_parallelism().map_or(1, usize::from).min(MAX_SCAN_THREADS);
        // An error means that the pool runs already; then its size stays.
        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|_| "prism-index".to_string())
            .build_global();
    });
}

impl FileStore {
    pub fn new() -> Self {
        size_thread_pool();
        Self {
            inner: RwLock::new(Inner::default()),
            next_id: AtomicU64::new(1),
            dirty: AtomicBool::new(false),
            mutation_seq: AtomicU64::new(0),
            saving: Mutex::new(()),
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(|e| e.into_inner())
    }

    fn new_id(&self) -> u64 {
        self.next_id.fetch_add(1, AtomicOrdering::Relaxed)
    }

    fn bump_mutation(&self) {
        self.mutation_seq.fetch_add(1, AtomicOrdering::Release);
    }

    pub fn volume_slot(&self, volume_id: &str) -> Option<VolumeSlot> {
        let inner = self.read();
        let slot = inner
            .segments()
            .find(|segment| segment.meta.volume_id == volume_id)
            .map(|segment| segment.slot);
        slot
    }

    pub fn replace_volume(
        &self,
        meta: VolumeMeta,
        nodes: impl IntoIterator<Item = FsNode>,
    ) -> VolumeSlot {
        self.replace_volume_checked(meta, nodes, || true)
            .expect("a replace with no check always commits")
    }

    pub fn replace_volume_checked(
        &self,
        meta: VolumeMeta,
        nodes: impl IntoIterator<Item = FsNode>,
        commit: impl FnOnce() -> bool,
    ) -> Option<VolumeSlot> {
        let segment = Segment::build(self.new_id(), meta, nodes);
        self.commit_built_segment(segment, commit)
    }

    pub fn replace_volume_batched_checked(
        &self,
        meta: VolumeMeta,
        batches: impl IntoIterator<Item = Vec<FsNode>>,
        commit: impl FnOnce() -> bool,
    ) -> Option<VolumeSlot> {
        let segment = Segment::build_batched(self.new_id(), meta, batches);
        self.commit_built_segment(segment, commit)
    }

    fn commit_built_segment(
        &self,
        mut segment: Segment,
        commit: impl FnOnce() -> bool,
    ) -> Option<VolumeSlot> {
        if !commit() {
            return None;
        }
        let (slot, old) = {
            let mut inner = self.write();
            let slot = inner
                .segs
                .iter()
                .position(|held| {
                    held.as_ref()
                        .is_some_and(|held| held.meta.volume_id == segment.meta.volume_id)
                })
                .or_else(|| inner.segs.iter().position(Option::is_none))
                .unwrap_or_else(|| {
                    inner.segs.push(None);
                    inner.segs.len() - 1
                });
            let slot = VolumeSlot::try_from(slot).expect("fewer than 65536 volumes");
            segment.slot = slot;
            let old = inner.segs[usize::from(slot)].replace(segment);
            self.bump_mutation();
            (slot, old)
        };
        drop(old);
        self.dirty.store(true, AtomicOrdering::Release);
        Some(slot)
    }

    pub fn remove_volume(&self, volume_id: &str) {
        let old = {
            let mut inner = self.write();
            let slot = inner.segs.iter().position(|held| {
                held.as_ref().is_some_and(|held| held.meta.volume_id == volume_id)
            });
            let removed = slot.and_then(|slot| inner.segs[slot].take());
            if removed.is_some() {
                self.bump_mutation();
            }
            removed
        };
        if old.is_some() {
            self.dirty.store(true, AtomicOrdering::Release);
        }
        drop(old);
    }

    pub fn apply(&self, slot: VolumeSlot, changes: &[FsChange]) -> bool {
        self.apply_inner(slot, changes, None)
    }

    pub fn apply_and_checkpoint(
        &self,
        slot: VolumeSlot,
        changes: &[FsChange],
        journal_id: u64,
        next_usn: i64,
    ) -> bool {
        self.apply_inner(slot, changes, Some((journal_id, next_usn)))
    }

    fn apply_inner(
        &self,
        slot: VolumeSlot,
        changes: &[FsChange],
        checkpoint: Option<(u64, i64)>,
    ) -> bool {
        let (due, changed) = {
            let mut inner = self.write();
            let Some(segment) = inner.segment_mut(slot) else {
                return false;
            };
            let mut changed = false;
            for change in changes {
                changed |= segment.apply_one(change);
            }
            if let Some(log) = segment.log.as_mut() {
                log.extend_from_slice(changes);
            }
            if let Some(log) = segment.save_log.as_mut() {
                log.extend_from_slice(changes);
            }
            if let Some((journal_id, next_usn)) = checkpoint {
                segment.meta.journal_id = journal_id;
                segment.meta.next_usn = next_usn;
            }
            if changed || checkpoint.is_some() {
                self.bump_mutation();
            }
            (segment.has_many_tombstones(), changed)
        };
        if changed {
            self.dirty.store(true, AtomicOrdering::Release);
        }
        if due {
            self.compact_slot(slot);
        }
        changed
    }

    pub fn accepts_children(&self, slot: VolumeSlot, record: u64) -> bool {
        let inner = self.read();
        let Some(segment) = inner.segment(slot) else {
            return false;
        };
        segment.entry_of(record).is_some_and(|entry| segment.accepts(entry))
    }

    pub fn paths_below(&self, prefix: &str) -> Vec<(String, bool)> {
        let prefix = prefix.to_lowercase();
        let inner = self.read();
        let mut paths = Vec::new();
        for segment in inner.segments() {
            for entry in 1..segment.entries() {
                let flags = segment.flags_of(entry);
                if flags & (FLAG_DEAD | FLAG_ROOT | FLAG_EXCLUDED) != 0 || !segment.parent_alive(entry) {
                    continue;
                }
                let path = segment.path_of(entry as u32);
                if path.to_lowercase().starts_with(&prefix) {
                    paths.push((path, flags & FLAG_DIRECTORY != 0));
                }
            }
        }
        paths
    }

    pub fn folder_path(&self, slot: VolumeSlot, record: u64) -> Option<String> {
        let inner = self.read();
        let segment = inner.segment(slot)?;
        let entry = segment.entry_of(record).filter(|&entry| segment.accepts(entry))?;
        Some(segment.path_of(entry))
    }

    pub fn advance_checkpoint(&self, slot: VolumeSlot, journal_id: u64, next_usn: i64) {
        if let Some(segment) = self.write().segment_mut(slot) {
            segment.meta.journal_id = journal_id;
            segment.meta.next_usn = next_usn;
            self.bump_mutation();
        }
    }

    pub fn set_checkpoint(&self, slot: VolumeSlot, journal_id: u64, next_usn: i64) {
        if let Some(segment) = self.write().segment_mut(slot) {
            segment.meta.journal_id = journal_id;
            segment.meta.next_usn = next_usn;
            self.bump_mutation();
            self.dirty.store(true, AtomicOrdering::Release);
        }
    }

    pub fn volumes(&self) -> Vec<VolumeMeta> {
        self.read().segments().map(|segment| segment.meta.clone()).collect()
    }

    pub fn live_count(&self, slot: VolumeSlot) -> u64 {
        self.read().segment(slot).map_or(0, Segment::live)
    }

    /// Private heap bytes held by the store (owned base buffers + live deltas).
    /// Zero for a clean memory-mapped snapshot.
    pub fn memory_bytes(&self) -> usize {
        self.read().segments().map(Segment::heap_bytes).sum()
    }

    /// The size of the change overlay: what the next save merges into the file.
    pub fn overlay_len(&self) -> usize {
        self.read().segments().map(|segment| segment.delta.parent.len() + segment.delta.override_count()).sum()
    }

    /// File-backed memory-mapped bytes held by the store.
    pub fn mapped_bytes(&self) -> usize {
        self.read().segments().map(Segment::mapped_bytes).sum()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.load(AtomicOrdering::Acquire)
    }

    pub fn candidates(
        &self,
        query: &NameQuery<'_>,
        limit: usize,
        typos: bool,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> IndexCandidates {
        let wanted = (limit * CANDIDATES_PER_RESULT).max(MIN_CANDIDATES);
        let inner = self.read();
        let mut hits = inner.top_hits(query, wanted, is_cancelled);
        if typos && query.wants_typos() && !inner.has_strong_hit(&hits, query) && !is_cancelled() {
            let mut closeness = Closeness::new(query);
            for hit in &mut hits {
                if let Some(rank) =
                    inner.close_name_rank(inner.seg(hit.seg), hit.name as usize, &mut closeness)
                {
                    *hit = Hit {
                        score: inner.close_entry_rank(rank, inner.seg(hit.seg), hit.index as usize),
                        typo: true,
                        ..*hit
                    };
                }
            }
            let typo_hits = inner.typo_hits(query, MAX_TYPO_HITS, &hits, is_cancelled);
            hits.extend(typo_hits);
            inner.rank(&mut hits, wanted);
        }
        if is_cancelled() {
            return IndexCandidates::default();
        }
        let mut found = IndexCandidates::default();
        for hit in &hits {
            let entry = inner.seg(hit.seg).candidate(hit);
            if hit.typo {
                found.typos.push((entry, hit.score));
            } else {
                found.entries.push(entry);
            }
        }
        found
    }

    pub fn compact(&self) -> Option<Compaction> {
        let slots = self
            .read()
            .segments()
            .map(|segment| segment.slot)
            .collect::<Vec<_>>();
        slots
            .into_iter()
            .filter_map(|slot| self.compact_slot(slot))
            .reduce(|a, b| Compaction {
                dropped: a.dropped + b.dropped,
                kept: a.kept + b.kept,
                build: a.build + b.build,
                locked: a.locked + b.locked,
            })
    }

    fn compact_slot(&self, slot: VolumeSlot) -> Option<Compaction> {
        let started = Instant::now();
        let begun = self.compact_begin(slot)?;
        let Some((fresh, dropped)) = self.compact_build(slot, &begun) else {
            self.compact_abort(slot, begun.id);
            return None;
        };
        let build = started.elapsed();
        let kept = fresh.entries() - 1;
        let (locked, old) = self.compact_finish(slot, begun.id, fresh)?;
        drop(old);
        self.dirty.store(true, AtomicOrdering::Release);
        Some(Compaction { dropped, kept, build, locked })
    }

    fn compact_begin(&self, slot: VolumeSlot) -> Option<CompactionStart> {
        let mut inner = self.write();
        let segment = inner.segment_mut(slot)?;
        if segment.log.is_some()
            || (segment.deleted == 0
                && segment.hidden_seen.load(AtomicOrdering::Relaxed) == 0
                && segment.delta.is_empty())
        {
            return None;
        }
        segment.log = Some(Vec::new());
        Some(CompactionStart {
            id: segment.id,
            entries: segment.entries(),
            base_records: segment.base.record_keys.len(),
        })
    }

    fn compact_abort(&self, slot: VolumeSlot, id: u64) {
        if let Some(segment) = self.write().segment_mut(slot).filter(|s| s.id == id) {
            segment.log = None;
        }
    }

    fn with_segment<R>(&self, slot: VolumeSlot, id: u64, read: impl FnOnce(&Segment) -> R) -> Option<R> {
        let inner = self.read();
        let segment = inner.segment(slot).filter(|s| s.id == id)?;
        Some(read(segment))
    }

    fn compact_build(&self, slot: VolumeSlot, start: &CompactionStart) -> Option<(Segment, usize)> {
        let (id, entries, base_records) = (start.id, start.entries, start.base_records);
        let slices = |count: usize| {
            (0..count)
                .step_by(COMPACT_SLICE)
                .map(move |from| from..(from + COMPACT_SLICE).min(count))
        };

        let mut state = vec![0u8; entries];
        state[0] = 1;
        let mut stack = Vec::new();
        for range in slices(entries) {
            self.with_segment(slot, id, |segment| {
                for entry in range {
                    if state[entry] == 0 {
                        decide_kept(segment, entry, entries, &mut state, &mut stack);
                    }
                }
            })?;
        }
        let mut new_index = vec![NONE; entries];
        let mut count = 0u32;
        for (entry, &kept) in state.iter().enumerate() {
            if kept == 1 {
                new_index[entry] = count;
                count += 1;
            }
        }
        let kept = count as usize;

        let meta = self.with_segment(slot, id, |segment| segment.meta.clone())?;
        let mut fresh = SegmentBuilder::new(self.new_id(), meta);
        fresh.parent.reserve_exact(kept);
        fresh.display.reserve_exact(kept);
        fresh.flags.reserve_exact(kept);
        fresh.seq.reserve_exact(kept);
        fresh.next.reserve_exact(kept);

        let mut plain_map: Vec<u32> = Vec::new();
        let mut variant_map: Vec<u32> = Vec::new();
        for range in slices(entries) {
            self.with_segment(slot, id, |segment| {
                for entry in range {
                    if entry == 0 || state[entry] != 1 {
                        continue;
                    }
                    let old_display = segment.display_of(entry);
                    if old_display == NONE {
                        continue;
                    }
                    let (map, number) = if old_display & VARIANT_TAG == 0 {
                        (&mut plain_map, old_display as usize)
                    } else {
                        (&mut variant_map, (old_display & !VARIANT_TAG) as usize)
                    };
                    if number >= map.len() {
                        map.resize(number + 1, NONE);
                    }
                    if map[number] == NONE {
                        let exact = segment.display_name(entry);
                        let lower = segment.name_str(segment.lower_of(entry) as usize);
                        map[number] = fresh.intern_name(exact, lower)?.0;
                    }
                    let display = map[number];
                    let parent = segment.parent_of(entry);
                    let parent = if parent == NONE || parent as usize >= entries {
                        NONE
                    } else {
                        new_index[parent as usize]
                    };
                    let flags = segment.flags_of(entry);
                    let index = fresh.parent.len() as u32;
                    fresh.parent.push(parent);
                    fresh.display.push(display);
                    fresh.flags.push(flags);
                    fresh.seq.push(segment.seq_of(entry));
                    fresh.next.push(NONE);
                    if flags & FLAG_DEAD != 0 {
                        fresh.deleted += 1;
                    }
                    fresh.link(fresh.lower_of_display(display), index);
                }
                Some(())
            })??;
        }

        for range in slices(base_records) {
            self.with_segment(slot, id, |segment| {
                let keys = segment.base.record_keys.as_slice();
                let vals = segment.base.record_vals.as_slice();
                for pos in range {
                    let rec = keys[pos];
                    if segment.delta.record_overrides.contains_key(&rec) {
                        continue;
                    }
                    let old = vals[pos];
                    if old != NONE && (old as usize) < entries {
                        let mapped = new_index[old as usize];
                        if mapped != NONE {
                            fresh.set_record(u64::from(rec), mapped);
                        }
                    }
                }
            })?;
        }
        self.with_segment(slot, id, |segment| {
            for (&rec, &old) in &segment.delta.record_overrides {
                if old != NONE && (old as usize) < entries {
                    let mapped = new_index[old as usize];
                    if mapped != NONE {
                        fresh.set_record(u64::from(rec), mapped);
                    }
                }
            }
        })?;

        fresh.recompute_penalties();
        Some((fresh.finish(), entries - kept))
    }

    fn compact_finish(
        &self,
        slot: VolumeSlot,
        id: u64,
        mut fresh: Segment,
    ) -> Option<(Duration, Segment)> {
        let locked_at = Instant::now();
        let mut inner = self.write();
        let live = inner.segment_mut(slot).filter(|s| s.id == id)?;
        let log = live.log.take().unwrap_or_default();
        fresh.meta = live.meta.clone();
        fresh.slot = slot;
        for change in &log {
            fresh.apply_one(change);
        }
        let old = std::mem::replace(live, fresh);
        self.bump_mutation();
        Some((locked_at.elapsed(), old))
    }
}

struct CompactionStart {
    id: u64,
    entries: usize,
    base_records: usize,
}

fn decide_kept(
    segment: &Segment,
    start: usize,
    entries: usize,
    state: &mut [u8],
    stack: &mut Vec<usize>,
) {
    stack.clear();
    let mut current = start;
    let verdict = loop {
        match state[current] {
            0 => {}
            known => break known,
        }
        if segment.flags_of(current) & FLAG_DEAD != 0 {
            state[current] = 2;
            break 2;
        }
        stack.push(current);
        let parent = segment.parent_of(current);
        if parent == NONE || stack.len() > MAX_DEPTH {
            break 2;
        }
        if parent as usize >= entries {
            break 1;
        }
        if segment.flags_of(parent as usize) & FLAG_EXCLUDED != 0 {
            break 2;
        }
        current = parent as usize;
    };
    for &entry in stack.iter() {
        state[entry] = verdict;
    }
}

#[cfg(test)]
mod tests;
