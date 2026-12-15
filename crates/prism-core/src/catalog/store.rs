//! File store: the truth of the file index while Prism runs.
//!
//! One `Segment` per volume, split into an immutable `Base` and a tiny mutable
//! `Delta` overlay:
//! - On startup (or right after a build saves), `Base` maps `file-index.bin`
//!   directly with `memmap2` so all name pools, character masks, entry arrays,
//!   and sparse sorted MFT record tables live in file-backed pages with ~0 MiB
//!   of private heap RAM.
//! - Interning hash tables exist only transiently while `SegmentBuilder` builds
//!   or compacts a volume and are dropped immediately afterward.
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
//! - An excluded folder is stored (the journal reader needs to find it) but
//!   never shown and never gets children.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use memmap2::Mmap;
use neo_frizbee::{Config, Matcher, Pattern, PatternConfig, SortStrategy, SIMD_CHUNK_BYTES};
use rayon::prelude::*;

use super::search::{is_strong_match, name_score, path_depth, path_penalty, DIRECTORY_BONUS};
use super::types::CandidateEntry;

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
/// Compacts automatically when live journal overrides grow large.
const MAX_DELTA_OVERRIDES: usize = 16_384;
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

/// What the store found for a query.
#[derive(Default)]
pub struct IndexCandidates {
    pub entries: Vec<CandidateEntry>,
    pub typos: Vec<(CandidateEntry, i32)>,
}

/// A query parsed once per search.
pub struct NameQuery<'a> {
    full: &'a str,
    full_chars: usize,
    tokens: &'a [&'a str],
    mask: u32,
    long: bool,
    min_name_bytes: usize,
    substring_tokens: Vec<&'a str>,
    probe_tokens: &'a [&'a str],
}

#[derive(Clone, Copy)]
struct Hit {
    score: i32,
    index: u32,
    name: u32,
    seg: VolumeSlot,
    typo: bool,
    places: u32,
}

impl<'a> NameQuery<'a> {
    pub fn new(full: &'a str, tokens: &'a [&'a str]) -> Self {
        let full_chars = full.chars().count();
        let long = full_chars >= 3;
        let max_token_bytes = tokens.iter().map(|t| t.len()).max().unwrap_or(0);
        let min_name_bytes = if long { max_token_bytes } else { full.len() };
        Self {
            full,
            full_chars,
            tokens,
            mask: tokens.iter().fold(0, |mask, token| mask | char_mask(token)),
            long,
            min_name_bytes,
            substring_tokens: tokens
                .iter()
                .copied()
                .filter(|token| token.chars().count() >= 3)
                .collect(),
            probe_tokens: &tokens[..tokens.len().min(PROBE_TOKENS)],
        }
    }

    fn wants_typos(&self) -> bool {
        self.full.chars().filter(|c| c.is_alphanumeric()).count() >= MIN_TYPO_QUERY_CHARS
    }

    fn token_typos(token: &str) -> u16 {
        match token.chars().count() {
            0..=3 => 0,
            4..=7 => 1,
            _ => 2,
        }
    }

    fn typo_budget(&self) -> u32 {
        self.tokens.iter().map(|token| u32::from(Self::token_typos(token))).sum()
    }

    fn typo_matcher(&self) -> Matcher {
        let patterns = self
            .tokens
            .iter()
            .map(|token| {
                let typos = Self::token_typos(token);
                Pattern::new(token, PatternConfig::default().max_typos(Some(typos)))
            })
            .collect::<Vec<_>>();
        let config = Config { sort: SortStrategy::Unsorted, ..Config::default() };
        Matcher::from_patterns(&patterns, &config)
    }

    pub(super) fn admits(&self, name: &str) -> bool {
        if name.starts_with(self.full) {
            return true;
        }
        if !self.long {
            return false;
        }
        if !self.substring_tokens.is_empty()
            && self.substring_tokens.iter().all(|token| name.contains(token))
        {
            return true;
        }
        self.probe_tokens.iter().any(|token| starts_with_subsequence(name, token))
    }

    #[inline]
    fn base_score(&self, name: &str) -> Option<i32> {
        if self.admits(name) {
            name_score(name, false, self.tokens, self.full)
        } else {
            None
        }
    }
}

fn scan_threads() -> usize {
    rayon::current_num_threads().clamp(1, MAX_SCAN_THREADS)
}

fn starts_with_subsequence(name: &str, token: &str) -> bool {
    let mut wanted = token.chars();
    let Some(first) = wanted.next() else {
        return false;
    };
    let mut name_chars = name.chars();
    if name_chars.next() != Some(first) {
        return false;
    }
    let mut next = wanted.next();
    for character in name_chars {
        match next {
            None => return true,
            Some(expected) if expected == character => next = wanted.next(),
            Some(_) => {}
        }
    }
    next.is_none()
}

// ---------------------------------------------------------------------------
// Zero-copy backing buffers (Owned Vec or Mapped Mmap slice)
// ---------------------------------------------------------------------------

/// Contiguous read-only slice backed either by an owned `Vec<T>` or an aligned
/// region of a memory-mapped snapshot file.
pub(super) enum Buf<T: Copy> {
    Owned(Vec<T>),
    Mapped {
        mmap: Arc<Mmap>,
        offset: usize,
        len: usize,
        _marker: PhantomData<T>,
    },
}

impl<T: Copy> Default for Buf<T> {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl<T: Copy> Buf<T> {
    pub(super) fn owned(mut data: Vec<T>) -> Self {
        data.shrink_to_fit();
        Self::Owned(data)
    }

    pub(super) fn mapped(mmap: Arc<Mmap>, offset: usize, len: usize) -> Result<Self, String> {
        let byte_len = len
            .checked_mul(std::mem::size_of::<T>())
            .ok_or("a mapped section overflows usize")?;
        let end = offset.checked_add(byte_len).ok_or("a mapped section overflows usize")?;
        if end > mmap.len() {
            return Err("a mapped section extends past the file".into());
        }
        if len > 0 {
            let addr = mmap.as_ptr() as usize + offset;
            if !addr.is_multiple_of(std::mem::align_of::<T>()) {
                return Err("a mapped section is not aligned".into());
            }
        }
        Ok(Self::Mapped { mmap, offset, len, _marker: PhantomData })
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[T] {
        match self {
            Self::Owned(v) => v.as_slice(),
            Self::Mapped { mmap, offset, len, .. } => {
                if *len == 0 {
                    &[]
                } else {
                    // SAFETY: `mapped()` verified bounds and alignment, target is
                    // little-endian, and `T` is a plain integer (`u8`/`u16`/`u32`).
                    unsafe { std::slice::from_raw_parts(mmap.as_ptr().add(*offset).cast::<T>(), *len) }
                }
            }
        }
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Owned(v) => v.len(),
            Self::Mapped { len, .. } => *len,
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::Owned(v) => v.capacity() * std::mem::size_of::<T>(),
            Self::Mapped { .. } => 0,
        }
    }

    fn mapped_bytes(&self) -> usize {
        match self {
            Self::Owned(_) => 0,
            Self::Mapped { len, .. } => len * std::mem::size_of::<T>(),
        }
    }
}

/// UTF-8 buffer backed by either owned bytes or an `Mmap` region.
///
/// In `load_fast` mode `utf8_verified` starts `false` so zero payload pages
/// are faulted at startup; `slice` validates only the tiny fraction of strings
/// accessed before the background integrity scrub flips `utf8_verified` to `true`.
pub(super) struct TextBuf {
    buf: Buf<u8>,
    utf8_verified: AtomicBool,
}

impl Default for TextBuf {
    fn default() -> Self {
        Self {
            buf: Buf::default(),
            utf8_verified: AtomicBool::new(true),
        }
    }
}

impl TextBuf {
    fn from_string(mut s: String) -> Self {
        s.shrink_to_fit();
        Self {
            buf: Buf::Owned(s.into_bytes()),
            utf8_verified: AtomicBool::new(true),
        }
    }

    pub(super) fn from_buf_trusted(buf: Buf<u8>) -> Self {
        Self {
            buf,
            utf8_verified: AtomicBool::new(true),
        }
    }

    pub(super) fn from_buf_unverified(buf: Buf<u8>) -> Self {
        Self {
            buf,
            utf8_verified: AtomicBool::new(false),
        }
    }

    pub(super) fn validate_utf8(&self) -> Result<(), String> {
        std::str::from_utf8(self.buf.as_slice())
            .map_err(|_| "a text section is not UTF-8".to_string())?;
        self.utf8_verified.store(true, AtomicOrdering::Release);
        Ok(())
    }

    #[inline]
    pub(super) fn mark_verified(&self) {
        self.utf8_verified.store(true, AtomicOrdering::Release);
    }

    #[inline]
    pub(super) fn is_verified(&self) -> bool {
        self.utf8_verified.load(AtomicOrdering::Acquire)
    }

    #[inline]
    pub(super) fn as_str(&self) -> &str {
        if self.utf8_verified.load(AtomicOrdering::Acquire) {
            // SAFETY: validated UTF-8.
            unsafe { std::str::from_utf8_unchecked(self.buf.as_slice()) }
        } else {
            std::str::from_utf8(self.buf.as_slice()).unwrap_or("")
        }
    }

    #[inline]
    pub(super) fn slice(&self, start: usize, end: usize) -> &str {
        let Some(bytes) = self.buf.as_slice().get(start..end) else {
            return "";
        };
        if self.utf8_verified.load(AtomicOrdering::Acquire) {
            // SAFETY: entire buffer validated as UTF-8 and ends validated as char boundaries.
            unsafe { std::str::from_utf8_unchecked(bytes) }
        } else {
            std::str::from_utf8(bytes).unwrap_or("")
        }
    }

    #[inline]
    pub(super) fn as_bytes(&self) -> &[u8] {
        self.buf.as_slice()
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.buf.len()
    }

    fn heap_bytes(&self) -> usize {
        self.buf.heap_bytes()
    }

    fn mapped_bytes(&self) -> usize {
        self.buf.mapped_bytes()
    }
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
        let start = if name == 0 { 0 } else { ends[name - 1] as usize };
        self.names_text.slice(start, ends[name] as usize)
    }

    #[inline]
    pub(super) fn name_len(&self, name: usize) -> usize {
        let ends = self.names_ends.as_slice();
        let start = if name == 0 { 0 } else { ends[name - 1] as usize };
        (ends[name] as usize).saturating_sub(start)
    }

    #[inline]
    fn variant_str(&self, variant: usize) -> &str {
        let ends = self.variants_ends.as_slice();
        let start = if variant == 0 { 0 } else { ends[variant - 1] as usize };
        self.variants_text.slice(start, ends[variant] as usize)
    }

    /// Binary search for an exact lowercase name in the sorted `Base` pool.
    fn find_name(&self, lower: &str) -> Option<u32> {
        let len = lower.len();
        let mut lo = self.len_offsets[len.min(256)] as usize;
        let mut hi = if len < 256 {
            self.len_offsets[len + 1] as usize
        } else {
            self.names_ends.len()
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
        let start = if local == 0 { 0 } else { self.names_ends[local - 1] as usize };
        &self.names_text[start..self.names_ends[local] as usize]
    }

    #[inline]
    pub(super) fn name_len(&self, local: usize) -> usize {
        let start = if local == 0 { 0 } else { self.names_ends[local - 1] as usize };
        self.names_ends[local] as usize - start
    }

    #[inline]
    fn variant_str(&self, local: usize) -> &str {
        let start = if local == 0 { 0 } else { self.variants_ends[local - 1] as usize };
        &self.variants_text[start..self.variants_ends[local] as usize]
    }
}

// ---------------------------------------------------------------------------
// Transient builder (used only during `build` and `compact_build`)
// ---------------------------------------------------------------------------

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

struct SegmentBuilder {
    id: u64,
    meta: VolumeMeta,
    root_path: String,
    names: NamesBuilder,
    variants: VariantsBuilder,
    parent: Vec<u32>,
    display: Vec<u32>,
    flags: Vec<u16>,
    seq: Vec<u16>,
    next: Vec<u32>,
    records: HashMap<u32, u32>,
    deleted: usize,
}

impl SegmentBuilder {
    fn new(id: u64, meta: VolumeMeta) -> Self {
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

    fn entry_of(&self, record: u64) -> Option<u32> {
        if record >= MAX_RECORD {
            return None;
        }
        self.records.get(&(record as u32)).copied()
    }

    fn set_record(&mut self, record: u64, entry: u32) {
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

    fn lower_of_display(&self, display: u32) -> u32 {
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

    fn intern_name(&mut self, name: &str, lower: &str) -> Option<(u32, u32)> {
        let lower_number = self.names.intern(lower, name_hash(lower))?;
        if lower == name {
            return Some((lower_number, lower_number));
        }
        let variant = self.variants.intern(name, lower_number, name_hash(name))?;
        Some((VARIANT_TAG | variant, lower_number))
    }

    fn link(&mut self, name: u32, entry: u32) {
        let head = self.names.heads[name as usize];
        self.next[entry as usize] = head;
        self.names.heads[name as usize] = entry;
    }

    fn push_entry(&mut self, node: &FsNode, parent: u32, parent_below: u8) -> Option<u32> {
        let index = u32::try_from(self.parent.len()).ok().filter(|&i| i != NONE)?;
        let lower = node.name.to_lowercase();
        let (display, lower_number) = self.intern_name(&node.name, &lower)?;
        let flags = Segment::entry_flags(parent_below, node, &lower);
        self.parent.push(parent);
        self.display.push(display);
        self.flags.push(flags);
        self.seq.push(node.seq);
        self.next.push(NONE);
        self.link(lower_number, index);
        self.set_record(node.record, index);
        Some(index)
    }

    fn recompute_penalties(&mut self) {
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
                let penalty = (i32::from(parent_below) * PENALTY_STEP).max(path_penalty("", lower));
                let flags = self.flags[entry];
                self.flags[entry] = (flags & !FLAG_PENALTY_MASK)
                    | ((penalty / PENALTY_STEP) as u16 & FLAG_PENALTY_MASK);
                if flags & FLAG_DIRECTORY != 0 && flags & FLAG_EXCLUDED == 0 {
                    below[entry] = self.below_of(entry as u32);
                }
                done[entry] = true;
            }
        }
    }

    /// Freezes the built arrays into a compact `Segment`, sorting unique
    /// lowercase names by `(byte_len, lex)` so searches get O(1) length skips,
    /// O(1) name tie-breaking, and exact `(score, name)` cutoff pruning.
    fn finish(mut self) -> Segment {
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

        for l in 0..LEN_BUCKETS {
            let b_start = len_offsets[l] as usize;
            let b_end = if l < 256 {
                len_offsets[l + 1] as usize
            } else {
                name_count
            };
            if b_end.saturating_sub(b_start) <= 1 {
                continue;
            }
            if l < 256 {
                buckets[b_start..b_end].sort_unstable_by(|&a, &b| old_slice(a).cmp(old_slice(b)));
            } else {
                buckets[b_start..b_end].sort_unstable_by(|&a, &b| {
                    let (sa, sb) = (old_slice(a), old_slice(b));
                    sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb))
                });
            }
        }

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
        pairs.sort_unstable_by_key(|&(rec, _)| rec);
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
            log: None,
        }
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
    /// True when every entry in `1..entries` is mathematically guaranteed to
    /// have a live, non-excluded, acyclic ancestor chain to root (proven by
    /// `parent[e] < e` and live non-excluded parents, cleared on any delete or
    /// in-place exclusion/reparenting).
    pub(super) all_ancestors_live: bool,
    hidden_seen: AtomicUsize,
    log: Option<Vec<FsChange>>,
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

    /// Creates a segment from a validated (or fast/trusted mapped) `Base`.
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
            // Verify strict `(len, lex)` ordering and exact `len_offsets` buckets.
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

    // --- Accessors bridging Base and Delta ---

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
            self.base.names_masks.as_slice()[name]
        } else {
            self.delta.names_masks[name - base_n]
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
            self.base.names_heads.as_slice()[name]
        } else {
            self.delta.names_heads[name - base_n]
        }
    }

    #[inline]
    fn set_name_head(&mut self, name: usize, head: u32) {
        let base_n = self.base.names_ends.len();
        if name < base_n {
            self.delta.head_overrides.insert(name as u32, head);
        } else {
            self.delta.names_heads[name - base_n] = head;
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
            self.base.variants_lower.as_slice()[variant]
        } else {
            self.delta.variants_lower[variant - base_v]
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
            self.base.parent.as_slice()[entry]
        } else {
            self.delta.parent[entry - base_e]
        }
    }

    #[inline]
    fn set_parent(&mut self, entry: usize, value: u32) {
        let base_e = self.base.parent.len();
        if entry < base_e {
            self.delta.parent_overrides.insert(entry as u32, value);
        } else {
            self.delta.parent[entry - base_e] = value;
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
            self.base.display.as_slice()[entry]
        } else {
            self.delta.display[entry - base_e]
        }
    }

    #[inline]
    fn set_display(&mut self, entry: usize, value: u32) {
        let base_e = self.base.display.len();
        if entry < base_e {
            self.delta.display_overrides.insert(entry as u32, value);
        } else {
            self.delta.display[entry - base_e] = value;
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
            self.base.flags.as_slice()[entry]
        } else {
            self.delta.flags[entry - base_e]
        }
    }

    #[inline]
    fn set_flags(&mut self, entry: usize, value: u16) {
        let base_e = self.base.flags.len();
        if entry < base_e {
            self.delta.flags_overrides.insert(entry as u32, value);
        } else {
            self.delta.flags[entry - base_e] = value;
        }
    }

    #[inline]
    pub(super) fn seq_of(&self, entry: usize) -> u16 {
        let base_e = self.base.seq.len();
        if entry < base_e {
            self.base.seq.as_slice()[entry]
        } else {
            self.delta.seq[entry - base_e]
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
            self.base.next.as_slice()[entry]
        } else {
            self.delta.next[entry - base_e]
        }
    }

    #[inline]
    fn set_next(&mut self, entry: usize, value: u32) {
        let base_e = self.base.next.len();
        if entry < base_e {
            self.delta.next_overrides.insert(entry as u32, value);
        } else {
            self.delta.next[entry - base_e] = value;
        }
    }

    fn entry_of(&self, record: u64) -> Option<u32> {
        if record >= MAX_RECORD {
            return None;
        }
        let key = record as u32;
        if !self.delta.record_overrides.is_empty() {
            if let Some(&entry) = self.delta.record_overrides.get(&key) {
                return (entry != NONE).then_some(entry);
            }
        }
        let pos = self.base.record_keys.as_slice().binary_search(&key).ok()?;
        let entry = self.base.record_vals.as_slice()[pos];
        (entry != NONE).then_some(entry)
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
        debug_assert!(display != NONE, "the root entry has no name");
        if display & VARIANT_TAG == 0 {
            self.name_str(display as usize)
        } else {
            self.variant_str((display & !VARIANT_TAG) as usize)
        }
    }

    fn display_len(&self, entry: usize) -> usize {
        let display = self.display_of(entry);
        debug_assert!(display != NONE, "the root entry has no name");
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
        debug_assert!(display != NONE, "the root entry has no name");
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
        for _ in 0..MAX_DEPTH {
            if from == ancestor {
                return true;
            }
            from = self.parent_of(from as usize);
            if from == NONE {
                return false;
            }
        }
        true
    }

    fn path_of(&self, entry: u32) -> String {
        let mut chain: Vec<u32> = Vec::with_capacity(16);
        let mut current = entry;
        while current != NONE && chain.len() < MAX_DEPTH {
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

    fn entry_flags(parent_below: u8, node: &FsNode, lower: &str) -> u16 {
        let penalty = (i32::from(parent_below) * PENALTY_STEP).max(path_penalty("", lower));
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
        let mut depth = 0u32;
        let mut length = 0u32;
        let mut current = entry;
        let mut base = 0;
        for _ in 0..MAX_DEPTH {
            if current == NONE {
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
            let end = u32::try_from(self.base.names_text.len() + self.delta.names_text.len() + lower.len()).ok()?;
            let _ = end;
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
            let _ = u32::try_from(self.base.variants_text.len() + self.delta.variants_text.len() + name.len()).ok()?;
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
        let head = self.name_head(name as usize);
        if head == entry {
            let next = self.next_of(entry as usize);
            self.set_name_head(name as usize, next);
            return;
        }
        let mut current = head;
        while current != NONE {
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
        // A folder cannot move under itself.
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
            self.deleted -= 1;
        }
        true
    }

    fn build(id: u64, meta: VolumeMeta, nodes: impl IntoIterator<Item = FsNode>) -> Self {
        let mut builder = SegmentBuilder::new(id, meta);
        let mut below = vec![builder.root_below()];
        let mut waiting: HashMap<u64, Vec<FsNode>> = HashMap::new();
        let mut work = Vec::new();
        for node in nodes {
            work.push(node);
            while let Some(node) = work.pop() {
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
                let Some(index) = builder.push_entry(&node, parent, below[parent as usize]) else {
                    continue;
                };
                below.push(if node.is_dir && !node.excluded {
                    builder.below_of(index)
                } else {
                    0
                });
                if let Some(children) = waiting.remove(&node.record) {
                    work.extend(children);
                }
            }
        }
        builder.finish()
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
}

impl Default for FileStore {
    fn default() -> Self {
        Self::new()
    }
}

fn replace_file_retry(temp: &Path, destination: &Path) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..4 {
        match crate::win32::replace_file(temp, destination) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_err = error;
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(20 * (attempt + 1)));
                }
            }
        }
    }
    Err(last_err)
}

impl FileStore {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(Inner::default()),
            next_id: AtomicU64::new(1),
            dirty: AtomicBool::new(false),
            mutation_seq: AtomicU64::new(0),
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
        let mut segment = Segment::build(self.new_id(), meta, nodes);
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

    fn apply_inner(&self, slot: VolumeSlot, changes: &[FsChange], checkpoint: Option<(u64, i64)>) -> bool {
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

    /// File-backed memory-mapped bytes held by the store.
    pub fn mapped_bytes(&self) -> usize {
        self.read().segments().map(Segment::mapped_bytes).sum()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.load(AtomicOrdering::Acquire)
    }

    /// Streams the snapshot to `<path>.tmp` and atomically replaces `path`.
    /// If this store already maps `path`, releases and re-maps it cleanly.
    pub fn save(&self, path: &Path) -> Result<u64, String> {
        self.save_inner(path, false)
    }

    /// Streams the snapshot to `<path>.tmp`, atomically replaces `path`, and
    /// switches all segments to zero-copy memory-mapped backing so private heap
    /// RAM drops to ~0 MiB even immediately after an initial walk.
    pub fn save_and_map(&self, path: &Path) -> Result<u64, String> {
        self.save_inner(path, true)
    }

    fn save_inner(&self, path: &Path, remap: bool) -> Result<u64, String> {
        self.dirty.store(false, AtomicOrdering::Release);
        let temp = crate::win32::unique_temp_path(path);

        for attempt in 0..3 {
            let seq_before = self.mutation_seq.load(AtomicOrdering::Acquire);
            let (written, mapped_same) = {
                let inner = self.read();
                let segments: Vec<&Segment> = inner.segments().collect();
                let written = super::snapshot::write_stream(&temp, &segments);
                let same = inner.mapped_path.as_deref() == Some(path);
                (written, same)
            };
            let mut bytes = match written {
                Ok(bytes) => bytes,
                Err(error) => {
                    let _ = std::fs::remove_file(&temp);
                    self.dirty.store(true, AtomicOrdering::Release);
                    return Err(error);
                }
            };

            let need_swap = remap || mapped_same;
            if !need_swap {
                return match replace_file_retry(&temp, path) {
                    Ok(()) => Ok(bytes),
                    Err(error) => {
                        let _ = std::fs::remove_file(&temp);
                        self.dirty.store(true, AtomicOrdering::Release);
                        Err(error)
                    }
                };
            }

            // Re-mapping or overwriting our own mapped file: briefly take the
            // write lock so Windows releases the old mapping before MoveFileExW.
            let mut inner = self.write();
            if self.mutation_seq.load(AtomicOrdering::Acquire) != seq_before {
                if attempt < 2 {
                    drop(inner);
                    continue;
                }
                // Final attempt under write lock so continuous USN traffic cannot starve a save.
                let segments: Vec<&Segment> = inner.segments().collect();
                bytes = match super::snapshot::write_stream(&temp, &segments) {
                    Ok(written_bytes) => written_bytes,
                    Err(error) => {
                        let _ = std::fs::remove_file(&temp);
                        self.dirty.store(true, AtomicOrdering::Release);
                        return Err(error);
                    }
                };
            }

            let meta_slots: Vec<(VolumeSlot, usize, bool)> = inner
                .segments()
                .map(|seg| (seg.slot, seg.deleted, seg.all_ancestors_live))
                .collect();
            let old_segs = std::mem::take(&mut inner.segs);
            let old_mapped_path = inner.mapped_path.take();
            // Drop old Mmap handles so Windows allows replacing `path`.
            drop(old_segs);

            match replace_file_retry(&temp, path) {
                Ok(()) => match super::snapshot::read_trusted(path) {
                    Ok(fresh_segments) => {
                        self.install_remapped(&mut inner, fresh_segments, &meta_slots, path.to_path_buf());
                        return Ok(bytes);
                    }
                    Err(error) => {
                        self.dirty.store(true, AtomicOrdering::Release);
                        return Err(error);
                    }
                },
                Err(error) => {
                    // Restore segments from the valid unique temp file (or old path) so the
                    // live store is never left empty if rename fails.
                    let restored = match super::snapshot::read_trusted(&temp) {
                        Ok(segs) => Ok((segs, temp)),
                        Err(_) => {
                            let _ = std::fs::remove_file(&temp);
                            match old_mapped_path {
                                Some(old_path) => super::snapshot::read_trusted(&old_path)
                                    .map(|segs| (segs, old_path)),
                                None => Err("no backup".to_string()),
                            }
                        }
                    };
                    if let Ok((fresh_segments, restored_path)) = restored {
                        self.install_remapped(&mut inner, fresh_segments, &meta_slots, restored_path);
                    }
                    self.dirty.store(true, AtomicOrdering::Release);
                    return Err(error);
                }
            }
        }
        let _ = std::fs::remove_file(&temp);
        self.dirty.store(true, AtomicOrdering::Release);
        Err("save interrupted by concurrent updates".into())
    }

    fn install_remapped(
        &self,
        inner: &mut Inner,
        fresh_segments: Vec<Segment>,
        meta_slots: &[(VolumeSlot, usize, bool)],
        mapped_path: PathBuf,
    ) {
        let max_slot = meta_slots
            .iter()
            .map(|&(s, _, _)| usize::from(s) + 1)
            .max()
            .unwrap_or(0);
        inner.segs.resize_with(max_slot, || None);
        for (mut seg, &(slot, deleted, all_ancestors_live)) in
            fresh_segments.into_iter().zip(meta_slots)
        {
            seg.slot = slot;
            // Fresh id invalidates any concurrent compaction whose base arrays and `log` no longer match.
            seg.id = self.new_id();
            seg.deleted = deleted;
            seg.all_ancestors_live = all_ancestors_live;
            inner.segs[usize::from(slot)] = Some(seg);
        }
        inner.mapped_path = Some(mapped_path);
        self.bump_mutation();
    }

    /// Maps and fully verifies a v6 snapshot file with zero heap copies of the base arrays.
    pub fn load(path: &Path) -> Result<FileStore, String> {
        let segments = super::snapshot::read(path)?;
        Self::from_loaded_segments(path, segments)
    }

    /// Sub-millisecond cold startup load: validates header, volume count,
    /// metadata, `len_offsets`, section alignment/bounds, and trailer without
    /// faulting payload pages. Pair with asynchronous `verify_snapshot`.
    pub fn load_fast(path: &Path) -> Result<FileStore, String> {
        let segments = super::snapshot::read_fast(path)?;
        Self::from_loaded_segments(path, segments)
    }

    /// Runs full parallel CRC32C, UTF-8, and structural verification on `path`
    /// using a temporary mapping that is immediately unmapped on return.
    pub fn verify_snapshot(path: &Path) -> Result<(), String> {
        super::snapshot::verify_file(path)
    }

    /// Marks every currently mapped segment's text pools as UTF-8 verified
    /// after an asynchronous `verify_snapshot` succeeds.
    pub fn mark_verified(&self) {
        let inner = self.read();
        for segment in inner.segments() {
            segment.base.names_text.mark_verified();
            segment.base.variants_text.mark_verified();
        }
    }

    fn from_loaded_segments(path: &Path, segments: Vec<Segment>) -> Result<FileStore, String> {
        let store = FileStore::new();
        {
            let mut inner = store.write();
            for mut segment in segments {
                segment.id = store.new_id();
                segment.slot = VolumeSlot::try_from(inner.segs.len())
                    .map_err(|_| "too many volumes".to_string())?;
                inner.segs.push(Some(segment));
            }
            inner.mapped_path = Some(path.to_path_buf());
        }
        Ok(store)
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

        // Preserve live record mappings from both base and delta overrides.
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

impl Segment {
    fn candidate(&self, hit: &Hit) -> CandidateEntry {
        let entry = hit.index as usize;
        let is_directory = self.flags_of(entry) & FLAG_DIRECTORY != 0;
        CandidateEntry {
            id: i64::from(self.slot) << 32 | i64::from(hit.index),
            display_path: self.path_of(hit.index),
            lower_name: self.name_str(hit.name as usize).to_string(),
            is_directory,
        }
    }
}

impl Inner {
    fn compare(&self, left: &Hit, right: &Hit) -> Ordering {
        self.compare_names(left, right)
            .then_with(|| self.places(left).cmp(&self.places(right)))
            .then_with(|| (left.seg, left.index).cmp(&(right.seg, right.index)))
    }

    fn compare_names(&self, left: &Hit, right: &Hit) -> Ordering {
        right.score.cmp(&left.score).then_with(|| {
            if left.seg == right.seg {
                if left.name == right.name {
                    return Ordering::Equal;
                }
                let seg = self.seg(left.seg);
                let base_n = seg.base.names_ends.len() as u32;
                if left.name < base_n && right.name < base_n {
                    // `Base` names are sorted strictly ascending by `(byte_len, lex)`.
                    return left.name.cmp(&right.name);
                }
                let left_name = seg.name_str(left.name as usize);
                let right_name = seg.name_str(right.name as usize);
                return left_name
                    .len()
                    .cmp(&right_name.len())
                    .then_with(|| left_name.cmp(right_name));
            }
            let left_name = self.seg(left.seg).name_str(left.name as usize);
            let right_name = self.seg(right.seg).name_str(right.name as usize);
            left_name.len().cmp(&right_name.len()).then_with(|| left_name.cmp(right_name))
        })
    }

    fn places(&self, hit: &Hit) -> u32 {
        if hit.places == NO_PLACES {
            self.seg(hit.seg).places_of(hit.index)
        } else {
            hit.places
        }
    }

    fn fill_places(&self, hit: &mut Hit) {
        if hit.places == NO_PLACES {
            hit.places = self.seg(hit.seg).places_of(hit.index);
        }
    }

    fn keep_best(&self, hits: &mut Vec<Hit>, wanted: usize) {
        if hits.len() <= wanted {
            return;
        }
        hits.select_nth_unstable_by(wanted - 1, |a, b| self.compare_names(a, b));
        let edge = hits[wanted - 1];
        let mut tied = 0;
        for hit in hits.iter_mut() {
            if self.compare_names(hit, &edge) == Ordering::Equal {
                self.fill_places(hit);
                tied += 1;
            }
        }
        if tied > 1 {
            hits.select_nth_unstable_by(wanted - 1, |a, b| self.compare(a, b));
        }
        hits.truncate(wanted);
    }

    fn rank(&self, hits: &mut Vec<Hit>, wanted: usize) {
        self.keep_best(hits, wanted);
        hits.sort_unstable_by(|a, b| self.compare_names(a, b));
        for index in 1..hits.len() {
            if self.compare_names(&hits[index - 1], &hits[index]) == Ordering::Equal {
                self.fill_places(&mut hits[index - 1]);
                self.fill_places(&mut hits[index]);
            }
        }
        hits.sort_unstable_by(|a, b| self.compare(a, b));
    }

    fn top_hits(
        &self,
        query: &NameQuery<'_>,
        wanted: usize,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        let mut hits = Vec::new();
        for segment in self.segments() {
            let base_total = segment.base.names_ends.len();
            let start = segment.base.len_offsets[query.min_name_bytes.min(256)] as usize;
            let span = base_total.saturating_sub(start);
            let shared_floor = AtomicU64::new(pack_floor(i32::MIN, u32::MAX));
            let threads = scan_threads()
                .min(span.div_ceil(MIN_ROWS_PER_THREAD))
                .max(1);
            let mut found = if span == 0 {
                Vec::new()
            } else if threads == 1 {
                self.scan_base(segment, start..base_total, query, wanted, &shared_floor, is_cancelled)
            } else {
                let chunk = span.div_ceil(threads).max(1);
                (0..threads)
                    .into_par_iter()
                    .flat_map_iter(|worker| {
                        let lo = start + worker * chunk;
                        let hi = (lo + chunk).min(base_total);
                        if lo < hi {
                            self.scan_base(segment, lo..hi, query, wanted, &shared_floor, is_cancelled)
                        } else {
                            Vec::new()
                        }
                    })
                    .collect()
            };
            if !segment.delta.names_ends.is_empty() && !is_cancelled() {
                found.extend(self.scan_delta(segment, query, wanted, is_cancelled));
            }
            self.keep_best(&mut found, wanted);
            hits.extend(found);
        }
        self.rank(&mut hits, wanted);
        hits
    }

    /// Scans sorted immutable base slices with exact `(score, name)` cutoff
    /// pruning shared across workers.
    fn scan_base(
        &self,
        segment: &Segment,
        range: std::ops::Range<usize>,
        query: &NameQuery<'_>,
        wanted: usize,
        shared_floor: &AtomicU64,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        let masks = segment.base.names_masks.as_slice();
        let ends = segment.base.names_ends.as_slice();
        let names_text = &segment.base.names_text;
        let query_mask = query.mask;

        let mut hits = Vec::new();
        let mut floor_score = i32::MIN;
        let mut floor_name = u32::MAX;
        let mut hidden = 0usize;
        let mut cursor = range.start;

        while cursor < range.end {
            if is_cancelled() {
                return Vec::new();
            }
            let block_end = range.end.min(cursor + CANCEL_CHECK_INTERVAL);
            let mut i = cursor;
            while i < block_end {
                let chunk_end = (i + 16).min(block_end);
                if chunk_end - i == 16 {
                    let mut any = false;
                    for &m in &masks[i..i + 16] {
                        any |= m & query_mask == query_mask;
                    }
                    if !any {
                        i = chunk_end;
                        continue;
                    }
                }
                let global = shared_floor.load(AtomicOrdering::Relaxed);
                if global != 0 {
                    let (gs, gn) = unpack_floor(global);
                    if gs > floor_score || (gs == floor_score && gn < floor_name) {
                        floor_score = gs;
                        floor_name = gn;
                    }
                }
                for name in i..chunk_end {
                    if masks[name] & query_mask != query_mask {
                        continue;
                    }
                    let start = if name == 0 { 0 } else { ends[name - 1] as usize };
                    let text = names_text.slice(start, ends[name] as usize);
                    let Some(base_score) = query.base_score(text) else {
                        continue;
                    };
                    let name_u32 = name as u32;
                    if pruned_by_floor(base_score + DIRECTORY_BONUS, name_u32, floor_score, floor_name) {
                        continue;
                    }
                    self.expand_base_name(
                        segment,
                        name,
                        base_score,
                        wanted,
                        &mut hits,
                        &mut floor_score,
                        &mut floor_name,
                        shared_floor,
                        &mut hidden,
                    );
                }
                i = chunk_end;
            }
            cursor = block_end;
        }

        if hidden > 0 {
            segment.hidden_seen.fetch_add(hidden, AtomicOrdering::Relaxed);
        }
        hits
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_base_name(
        &self,
        segment: &Segment,
        name: usize,
        base_score: i32,
        wanted: usize,
        hits: &mut Vec<Hit>,
        floor_score: &mut i32,
        floor_name: &mut u32,
        shared_floor: &AtomicU64,
        hidden: &mut usize,
    ) {
        let name_u32 = name as u32;
        let total_entries = segment.entries();
        let mut entry = segment.name_head(name);
        while entry != NONE {
            let current = entry as usize;
            if current >= total_entries {
                break;
            }
            entry = segment.next_of(current);
            let flags = segment.flags_of(current);
            if flags & (FLAG_DEAD | FLAG_EXCLUDED) != 0 {
                continue;
            }
            let dir_bonus = if flags & FLAG_DIRECTORY != 0 { DIRECTORY_BONUS } else { 0 };
            let score = base_score + dir_bonus - i32::from(flags & FLAG_PENALTY_MASK) * PENALTY_STEP;
            if pruned_by_floor(score, name_u32, *floor_score, *floor_name) {
                continue;
            }
            if !segment.parent_alive(current) {
                *hidden += 1;
                continue;
            }
            hits.push(Hit {
                score,
                index: current as u32,
                name: name_u32,
                seg: segment.slot,
                typo: false,
                places: NO_PLACES,
            });
            if hits.len() >= wanted * 2 {
                self.tighten_base_floor(hits, wanted, floor_score, floor_name, shared_floor);
            }
        }
        // As soon as this worker collects `wanted` hits for the first time,
        // tighten and publish the floor immediately so remaining names prune early.
        if *floor_score == i32::MIN && hits.len() >= wanted {
            self.tighten_base_floor(hits, wanted, floor_score, floor_name, shared_floor);
        }
    }

    fn tighten_base_floor(
        &self,
        hits: &mut Vec<Hit>,
        wanted: usize,
        floor_score: &mut i32,
        floor_name: &mut u32,
        shared_floor: &AtomicU64,
    ) {
        if hits.len() < wanted {
            return;
        }
        if hits.len() > wanted {
            self.keep_best(hits, wanted);
        } else {
            hits.select_nth_unstable_by(wanted - 1, |a, b| self.compare_names(a, b));
        }
        // After `keep_best` or `select_nth_unstable_by(wanted - 1, compare_names)`,
        // `hits[wanted - 1]` holds the exact worst `(score, name)` in `hits`.
        let edge = hits[wanted - 1];
        let packed = pack_floor(edge.score, edge.name);
        let prev = shared_floor.fetch_max(packed, AtomicOrdering::Relaxed);
        let (fs, fnm) = unpack_floor(prev.max(packed));
        *floor_score = fs;
        *floor_name = fnm;
    }

    /// Scans the small delta name pool added by live USN journal events.
    fn scan_delta(
        &self,
        segment: &Segment,
        query: &NameQuery<'_>,
        wanted: usize,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        let base_names = segment.base.names_ends.len();
        let mut hits = Vec::new();
        let mut floor = i32::MIN;
        let mut hidden = 0usize;
        for local in 0..segment.delta.names_ends.len() {
            if local % CANCEL_CHECK_INTERVAL == 0 && is_cancelled() {
                return Vec::new();
            }
            if segment.delta.names_masks[local] & query.mask != query.mask {
                continue;
            }
            let text = segment.delta.name_str(local);
            let Some(base_score) = query.base_score(text) else {
                continue;
            };
            self.expand_delta_name(
                segment,
                base_names + local,
                base_score,
                wanted,
                &mut hits,
                &mut floor,
                &mut hidden,
            );
        }
        if hidden > 0 {
            segment.hidden_seen.fetch_add(hidden, AtomicOrdering::Relaxed);
        }
        hits
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_delta_name(
        &self,
        segment: &Segment,
        name: usize,
        base_score: i32,
        wanted: usize,
        hits: &mut Vec<Hit>,
        floor: &mut i32,
        hidden: &mut usize,
    ) {
        let total_entries = segment.entries();
        let mut entry = segment.name_head(name);
        while entry != NONE {
            let current = entry as usize;
            if current >= total_entries {
                break;
            }
            entry = segment.next_of(current);
            let flags = segment.flags_of(current);
            if flags & (FLAG_DEAD | FLAG_EXCLUDED) != 0 {
                continue;
            }
            let dir_bonus = if flags & FLAG_DIRECTORY != 0 { DIRECTORY_BONUS } else { 0 };
            let score = base_score + dir_bonus - i32::from(flags & FLAG_PENALTY_MASK) * PENALTY_STEP;
            if score < *floor {
                continue;
            }
            if !segment.parent_alive(current) {
                *hidden += 1;
                continue;
            }
            hits.push(Hit {
                score,
                index: current as u32,
                name: name as u32,
                seg: segment.slot,
                typo: false,
                places: NO_PLACES,
            });
            if hits.len() >= wanted * 8 {
                self.keep_best(hits, wanted);
                *floor = hits.iter().map(|hit| hit.score).min().unwrap_or(i32::MIN);
            }
        }
    }

    fn has_strong_hit(&self, hits: &[Hit], query: &NameQuery<'_>) -> bool {
        hits.iter().any(|hit| {
            let segment = self.seg(hit.seg);
            let directory = segment.flags_of(hit.index as usize) & FLAG_DIRECTORY != 0;
            is_strong_match(
                segment.name_str(hit.name as usize),
                directory,
                query.tokens,
                query.full,
            )
        })
    }

    fn close_name_rank(&self, segment: &Segment, name: usize, closeness: &mut Closeness) -> Option<i32> {
        let text = segment.name_str(name);
        let distance = closeness.distance(text)?;
        Some(closeness.base + (TYPO_FAR - distance) as i32 * CLOSE_EDIT_STEP - text.len().min(80) as i32)
    }

    fn close_entry_rank(&self, name_rank: i32, segment: &Segment, entry: usize) -> i32 {
        let flags = segment.flags_of(entry);
        let directory_bonus = if flags & FLAG_DIRECTORY != 0 { DIRECTORY_BONUS } else { 0 };
        let penalty = i32::from(flags & FLAG_PENALTY_MASK) * PENALTY_STEP;
        name_rank + directory_bonus - penalty
    }

    fn typo_hits(
        &self,
        query: &NameQuery<'_>,
        wanted: usize,
        admitted: &[Hit],
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        let mut hits = Vec::new();
        for segment in self.segments() {
            if is_cancelled() {
                return Vec::new();
            }
            hits.extend(self.typo_hits_in(segment, query, wanted, admitted, is_cancelled));
        }
        self.rank(&mut hits, wanted);
        hits
    }

    fn typo_hits_in(
        &self,
        segment: &Segment,
        query: &NameQuery<'_>,
        wanted: usize,
        admitted: &[Hit],
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<Hit> {
        let mut admitted_ids = admitted
            .iter()
            .filter(|hit| hit.seg == segment.slot)
            .map(|hit| hit.index)
            .collect::<Vec<_>>();
        admitted_ids.sort_unstable();
        let mut hits = Vec::new();
        let min_typo_bytes = query.full_chars.saturating_sub(1);
        let base_start = segment.base.len_offsets[min_typo_bytes.min(256)] as usize;
        self.typo_hits_in_pool(
            segment,
            segment.base.names_text.as_bytes(),
            segment.base.names_text.is_verified(),
            segment.base.names_ends.as_slice(),
            segment.base.names_masks.as_slice(),
            base_start..segment.base.names_ends.len(),
            0,
            query,
            wanted,
            &admitted_ids,
            is_cancelled,
            &mut hits,
        );
        if !segment.delta.names_ends.is_empty() && !is_cancelled() {
            self.typo_hits_in_pool(
                segment,
                segment.delta.names_text.as_bytes(),
                true,
                &segment.delta.names_ends,
                &segment.delta.names_masks,
                0..segment.delta.names_ends.len(),
                segment.base.names_ends.len(),
                query,
                wanted,
                &admitted_ids,
                is_cancelled,
                &mut hits,
            );
        }
        self.rank(&mut hits, wanted);
        hits
    }

    #[allow(clippy::too_many_arguments)]
    fn typo_hits_in_pool(
        &self,
        segment: &Segment,
        text: &[u8],
        text_verified: bool,
        ends: &[u32],
        masks: &[u32],
        range: std::ops::Range<usize>,
        name_offset: usize,
        query: &NameQuery<'_>,
        wanted: usize,
        admitted: &[u32],
        is_cancelled: &(dyn Fn() -> bool + Sync),
        hits: &mut Vec<Hit>,
    ) {
        let span = range.end.saturating_sub(range.start);
        if span == 0 || is_cancelled() {
            return;
        }
        const MAX_TYPO_BYTES: usize = TYPO_MAX_CHUNKS * SIMD_CHUNK_BYTES;
        let min_typo_bytes = query.full_chars.saturating_sub(1).max(1);
        let budget = query.typo_budget();

        let started = Instant::now();
        // Stage 1: parallel exact pre-filter (char bitmask + `Closeness::distance`).
        // Rejects >99.99% of names before invoking `neo_frizbee`.
        let threads = if span < 4_096 {
            1
        } else {
            scan_threads().min(span.div_ceil(32_768)).max(1)
        };
        let chunk = span.div_ceil(threads).max(1);

        let filter_worker = |worker: usize| -> Vec<(u32, usize)> {
            let lo = range.start + worker * chunk;
            let hi = (lo + chunk).min(range.end);
            if lo >= hi || is_cancelled() {
                return Vec::new();
            }
            let mut closeness = Closeness::new(query);
            let mut found = Vec::new();
            for idx in lo..hi {
                if (idx - lo).is_multiple_of(CANCEL_CHECK_INTERVAL) && is_cancelled() {
                    return Vec::new();
                }
                if (query.mask & !masks[idx]).count_ones() > budget {
                    continue;
                }
                let start = if idx == 0 { 0 } else { ends[idx - 1] as usize };
                let end = ends[idx] as usize;
                let length = end.saturating_sub(start);
                if length < min_typo_bytes || length > MAX_TYPO_BYTES {
                    continue;
                }
                let Some(slice) = text.get(start..end) else { continue };
                let name_str = if text_verified {
                    // SAFETY: validated UTF-8 text pool.
                    unsafe { std::str::from_utf8_unchecked(slice) }
                } else {
                    match std::str::from_utf8(slice) {
                        Ok(s) => s,
                        Err(_) => continue,
                    }
                };
                if let Some(dist) = closeness.distance(name_str) {
                    found.push((idx as u32, dist));
                }
            }
            found
        };

        let surviving: Vec<(u32, usize)> = if threads == 1 {
            filter_worker(0)
        } else {
            (0..threads).into_par_iter().flat_map_iter(filter_worker).collect()
        };
        if is_cancelled() || surviving.is_empty() {
            return;
        }

        // Stage 2: verify the tiny surviving set against `neo_frizbee` (for exact
        // multi-token typo budget parity) using a compact padded byte buffer.
        let mut packed_text = Vec::new();
        let mut spans: Vec<(usize, usize)> = Vec::with_capacity(surviving.len());
        for &(local, _) in &surviving {
            let idx = local as usize;
            let start = if idx == 0 { 0 } else { ends[idx - 1] as usize };
            let end = ends[idx] as usize;
            let off = packed_text.len();
            if let Some(slice) = text.get(start..end) {
                packed_text.extend_from_slice(slice);
                spans.push((off, slice.len()));
            } else {
                spans.push((off, 0));
            }
        }
        packed_text.resize(packed_text.len() + SIMD_CHUNK_BYTES, 0);

        let resolve = |pos: u32, chunks: &mut [*const u8; TYPO_MAX_CHUNKS]| {
            let (off, length) = spans[pos as usize];
            let count = length.div_ceil(SIMD_CHUNK_BYTES);
            if count == 0 || count > TYPO_MAX_CHUNKS {
                return None;
            }
            let base = packed_text[off..].as_ptr();
            for (chunk_idx, pointer) in chunks.iter_mut().take(count).enumerate() {
                *pointer = base.wrapping_add(chunk_idx * SIMD_CHUNK_BYTES);
            }
            Some((count, length as u16))
        };
        let mut matches = query
            .typo_matcher()
            .match_range_parallel_resolved(surviving.len(), &resolve, 1);
        let matched = started.elapsed();
        let match_count = matches.len();
        matches.sort_unstable_by(|a, b| {
            let (la, da) = surviving[a.index as usize];
            let (lb, db) = surviving[b.index as usize];
            da.cmp(&db).then_with(|| la.cmp(&lb))
        });

        let close_base = CLOSE_TYPO_SCORE * query.tokens.len() as i32;
        let total_entries = segment.entries();
        let is_base_pool = name_offset == 0;
        let mut floor_score = i32::MIN;
        let mut floor_name = u32::MAX;

        for found in matches {
            let (local, distance) = surviving[found.index as usize];
            let name = name_offset + local as usize;
            let text_len = spans[found.index as usize].1;
            let name_rank =
                close_base + (TYPO_FAR - distance) as i32 * CLOSE_EDIT_STEP - text_len.min(80) as i32;
            let max_score = name_rank + DIRECTORY_BONUS;
            if (is_base_pool && pruned_by_floor(max_score, local, floor_score, floor_name))
                || (!is_base_pool && max_score < floor_score)
            {
                continue;
            }
            let mut entry = segment.name_head(name);
            while entry != NONE {
                let current = entry as usize;
                if current >= total_entries {
                    break;
                }
                entry = segment.next_of(current);
                let flags = segment.flags_of(current);
                if flags & (FLAG_DEAD | FLAG_EXCLUDED) != 0 {
                    continue;
                }
                let score = self.close_entry_rank(name_rank, segment, current);
                if (is_base_pool && pruned_by_floor(score, local, floor_score, floor_name))
                    || (!is_base_pool && score < floor_score)
                {
                    continue;
                }
                if admitted.binary_search(&(current as u32)).is_ok()
                    || !segment.parent_alive(current)
                {
                    continue;
                }
                hits.push(Hit {
                    score,
                    index: current as u32,
                    name: name as u32,
                    seg: segment.slot,
                    typo: true,
                    places: NO_PLACES,
                });
                if hits.len() >= wanted * 2 {
                    self.keep_best(hits, wanted);
                    let edge = hits[wanted - 1];
                    floor_score = edge.score;
                    floor_name = edge.name;
                }
            }
            if floor_score == i32::MIN && hits.len() >= wanted {
                if hits.len() > wanted {
                    self.keep_best(hits, wanted);
                } else {
                    hits.select_nth_unstable_by(wanted - 1, |a, b| self.compare_names(a, b));
                }
                let edge = hits[wanted - 1];
                floor_score = edge.score;
                floor_name = edge.name;
            }
        }
        if super::catalog_debug_enabled() {
            eprintln!(
                "[catalog] typo pass matches={match_count} match_ms={} rank_ms={}",
                matched.as_millis(),
                (started.elapsed() - matched).as_millis()
            );
        }
    }
}

#[inline]
fn pack_floor(score: i32, name: u32) -> u64 {
    let s = (score as u32) ^ 0x8000_0000;
    let n = !name;
    (u64::from(s) << 32) | u64::from(n)
}

#[inline]
fn unpack_floor(packed: u64) -> (i32, u32) {
    let s = ((packed >> 32) as u32 ^ 0x8000_0000) as i32;
    let n = !(packed as u32);
    (s, n)
}

/// Exact 2-tuple cutoff for sorted `Base` names: returns `true` iff `(score, name)`
/// strictly loses under `compare_names` to every hit in the current top-`wanted` set.
#[inline]
fn pruned_by_floor(score: i32, name: u32, floor_score: i32, floor_name: u32) -> bool {
    score < floor_score || (score == floor_score && name > floor_name)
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

struct Closeness {
    query: Vec<char>,
    base: i32,
    edits: usize,
    name: Vec<char>,
    cells: Vec<usize>,
}

impl Closeness {
    fn new(query: &NameQuery<'_>) -> Self {
        Self {
            query: query.full.chars().collect(),
            base: CLOSE_TYPO_SCORE * query.tokens.len() as i32,
            edits: if query.full.chars().count() >= 8 { 2 } else { 1 },
            name: Vec::new(),
            cells: Vec::new(),
        }
    }

    fn distance(&mut self, name: &str) -> Option<usize> {
        let mut start = name.chars();
        let (first, second) = (start.next()?, start.next());
        let query = &self.query;
        let plausible = Some(&first) == query.first()
            || Some(&first) == query.get(1)
            || second.as_ref() == query.first();
        if !plausible {
            return None;
        }
        let distance = prefix_distance(query, name, &mut self.name, &mut self.cells);
        (distance <= self.edits).then_some(distance)
    }
}

fn prefix_distance(
    query: &[char],
    name: &str,
    name_chars: &mut Vec<char>,
    cells: &mut Vec<usize>,
) -> usize {
    name_chars.clear();
    name_chars.extend(name.chars().take(query.len() + 1));
    let name = &name_chars[..];
    let width = name.len() + 1;
    cells.clear();
    cells.resize((query.len() + 1) * width, 0);
    for (column, cell) in cells.iter_mut().take(width).enumerate() {
        *cell = column;
    }
    for row in 1..=query.len() {
        let wanted = query[row - 1];
        cells[row * width] = row;
        for column in 1..width {
            let cell = row * width + column;
            let found = name[column - 1];
            let mut best = (cells[cell - width - 1] + usize::from(wanted != found))
                .min(cells[cell - width] + 1)
                .min(cells[cell - 1] + 1);
            if row > 1 && column > 1 && wanted == name[column - 2] && query[row - 2] == found {
                best = best.min(cells[cell - 2 * width - 2] + 1);
            }
            cells[cell] = best;
        }
    }
    let last = query.len() * width;
    (query.len().saturating_sub(1)..=query.len() + 1)
        .filter(|&column| column < width)
        .map(|column| cells[last + column])
        .min()
        .unwrap_or(TYPO_FAR)
        .min(TYPO_FAR)
}

fn char_mask(text: &str) -> u32 {
    text.bytes().fold(0, |mask, byte| {
        mask | match byte {
            b'a'..=b'z' => 1 << (byte - b'a'),
            b'0'..=b'9' => 1 << 26,
            b'.' => 1 << 27,
            b'_' | b'-' | b' ' => 1 << 28,
            0x80..=0xff => 1 << 29,
            _ => 1 << 30,
        }
    })
}

#[cfg(test)]
mod tests;
