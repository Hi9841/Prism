//! File store: the truth of the file index while Prism runs.
//!
//! One `Segment` per volume: an immutable `Base` and a small `Delta` on top.
//! - The base is mapped from a snapshot file (`catalog::snapshot`), as it is.
//!   Its arrays are compact and are read in place, so they take no private
//!   memory, and a search brings only the pages that it reads into memory.
//! - Journal changes go to the delta, and as text to a list for the next save.
//!   That save adds them to the change log beside the snapshot (`log`). Only
//!   when the delta is large, a save merges it and writes a new snapshot
//!   (`persist`).
//! - No path text is stored: a result's path comes from the parent chain.
//!
//! Rules:
//! - An entry is reachable only through live ancestors. A removed folder is
//!   marked dead; its descendants stay until the next new base.
//! - A folder rename or move changes one entry; its children keep their parent
//!   number. Their places (depth and path length) come from the parent chain
//!   on demand, and the next new base has their penalties.
//! - An excluded folder is stored and a search finds it by name (with the
//!   penalty of noise), but it never gets children.

mod base;
mod buf;
mod builder;
mod delta;
mod exact;
mod log;
mod names;
pub mod persist;
mod search;
mod segment;
mod upkeep;

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

pub(super) use self::base::{build_base, Base, Source, Texts, MAX_KINDS};
pub(super) use self::buf::{Buf, Packed, Plain, RankBits, RecordMap, Small};
pub(super) use self::exact::ExactNames;
pub(super) use self::names::{NamePool, Symbols, SYMBOL_BYTES};
use self::persist::OnDisk;
pub use self::persist::{active_snapshot_path, forget_snapshot_in, has_snapshot_in, SNAPSHOT_CURRENT_FILE, SNAPSHOT_FILE};
pub use self::search::{IndexCandidates, NameQuery};
use self::search::{Closeness, Hit};
use self::segment::Segment;
pub use self::upkeep::{FolderAt, ListChange, RecordState};

const MAX_SCAN_THREADS: usize = 8;
const MIN_ROWS_PER_THREAD: usize = 100_000;
const CANCEL_CHECK_INTERVAL: usize = 16_384;
/// Entries selected per result slot to cover entries rejected after disk checks.
const CANDIDATES_PER_RESULT: usize = 15;
const MIN_CANDIDATES: usize = 150;
/// New and changed entries that make a save write a new snapshot. They take
/// about 5 MB of private memory, and a start applies them again (about 1 us
/// each).
const MAX_OVERLAY: usize = 1 << 16;
/// So many are merged in memory: a burst that is faster than the saves.
const MAX_OVERLAY_WITHOUT_SAVE: usize = 4 * MAX_OVERLAY;
/// Hidden entries that make a save write a new snapshot: 1/`HIDDEN_SHARE` of
/// the entries, at least `MIN_HIDDEN`.
const HIDDEN_SHARE: usize = 8;
const MIN_HIDDEN: usize = 10_000;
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
/// Length-bucket offset table size: exact byte lengths `0..=255` plus `>= 256`.
pub(super) const LEN_BUCKETS: usize = 257;
const ROOT_ENTRY: u32 = 0;
/// Record numbers from this value on are ignored (all indexed records fit in `u32`).
const MAX_RECORD: u64 = 1 << 27;
/// Longest parent chain followed before assuming a cycle.
const MAX_DEPTH: usize = 4096;
/// Longest lowercase name that is stored. NTFS names have at most 255 UTF-16
/// units, which are at most 765 bytes.
const MAX_NAME_BYTES: usize = 1024;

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

impl FsNode {
    fn kind_flags(&self) -> u16 {
        match (self.is_dir, self.excluded) {
            (false, _) => 0,
            (true, false) => FLAG_DIRECTORY,
            (true, true) => FLAG_DIRECTORY | FLAG_EXCLUDED,
        }
    }
}

/// The name that searches compare. It is the name itself when that has no
/// capital letter.
fn lowercase(name: &str) -> Cow<'_, str> {
    if name.bytes().all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase()) {
        return Cow::Borrowed(name);
    }
    Cow::Owned(name.to_lowercase())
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
// FileStore
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Inner {
    segs: Vec<Option<Segment>>,
    /// The snapshot that all segments map, if a change log can follow it.
    on_disk: Option<OnDisk>,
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

    /// Puts `base` in place of the base of the segment that `frozen` is a copy
    /// of, and applies the changes since then again. Returns the old segment,
    /// to be dropped without the lock. `None`: a new walk replaced it, or there
    /// were too many changes. Then the live segment stays as it is.
    fn renew(&mut self, frozen: &Segment, base: Arc<Base>) -> Option<Segment> {
        let live = self.segs.iter_mut().flatten().find(|live| live.id == frozen.id)?;
        let changes = live.pending.since_freeze.take()?;
        let mut fresh = Segment::new(live.id, live.meta.clone(), base);
        fresh.slot = live.slot;
        fresh.pending.on = true;
        fresh.pending.saved = (frozen.meta.journal_id, frozen.meta.next_usn);
        let mut rest = &changes[..];
        while let Some(change) = log::take_change(&mut rest) {
            fresh.apply(&change);
        }
        Some(std::mem::replace(live, fresh))
    }

    /// No `renew` comes after the last `freeze`.
    fn thaw(&mut self) {
        self.segs.iter_mut().flatten().for_each(|segment| segment.pending.since_freeze = None);
    }

    /// The live segments are the ones that these are copies of.
    fn is_same_as(&self, frozen: &[Segment]) -> bool {
        self.segments().map(|segment| segment.id).eq(frozen.iter().map(|segment| segment.id))
    }
}

pub struct FileStore {
    inner: RwLock<Inner>,
    next_id: AtomicU64,
    dirty: AtomicBool,
    /// Held for a whole save or compaction. Both replace the bases, with the
    /// changes since they started (`Segment::pending`).
    saving: Mutex<()>,
    /// See `take_damaged`.
    damaged: AtomicBool,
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
            saving: Mutex::new(()),
            damaged: AtomicBool::new(false),
        }
    }

    /// True one time after a base could not be merged: its file is damaged, and
    /// no save will do. The volumes have to be built again.
    pub fn take_damaged(&self) -> bool {
        self.damaged.swap(false, AtomicOrdering::AcqRel)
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
        self.replace_volume_batched_checked(meta, std::iter::once(nodes.into_iter().collect()), commit)
    }

    pub fn replace_volume_batched_checked(
        &self,
        meta: VolumeMeta,
        batches: impl IntoIterator<Item = Vec<FsNode>>,
        commit: impl FnOnce() -> bool,
    ) -> Option<VolumeSlot> {
        let base = Arc::new(builder::build(&meta, batches));
        self.commit_built_segment(Segment::new(self.new_id(), meta, base), commit)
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
            inner.on_disk = None;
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
                inner.on_disk = None;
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
                changed |= segment.apply(change);
            }
            if let Some((journal_id, next_usn)) = checkpoint {
                segment.meta.journal_id = journal_id;
                segment.meta.next_usn = next_usn;
            }
            // A damaged base cannot be merged: the next save has it built again.
            let due = segment.delta.len() > MAX_OVERLAY_WITHOUT_SAVE && !self.damaged.load(AtomicOrdering::Acquire);
            (due, changed)
        };
        if changed {
            self.dirty.store(true, AtomicOrdering::Release);
        }
        if due {
            // A save that runs now takes these changes. It does not wait here.
            if let Ok(_saving) = self.saving.try_lock() {
                self.compact_segments(|segment| segment.slot == slot);
            }
        }
        changed
    }

    pub fn accepts_children(&self, slot: VolumeSlot, record: u64) -> bool {
        let inner = self.read();
        let Some(segment) = inner.segment(slot) else {
            return false;
        };
        segment.folder_of(record).is_some()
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
        let entry = segment.folder_of(record)?;
        Some(segment.path_of(entry))
    }

    pub fn advance_checkpoint(&self, slot: VolumeSlot, journal_id: u64, next_usn: i64) {
        if let Some(segment) = self.write().segment_mut(slot) {
            segment.meta.journal_id = journal_id;
            segment.meta.next_usn = next_usn;
        }
    }

    pub fn set_checkpoint(&self, slot: VolumeSlot, journal_id: u64, next_usn: i64) {
        if let Some(segment) = self.write().segment_mut(slot) {
            segment.meta.journal_id = journal_id;
            segment.meta.next_usn = next_usn;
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

    /// Bytes of the bases that are private memory, because no file has them.
    pub fn owned_base_bytes(&self) -> usize {
        self.read().segments().map(|segment| segment.base.bytes().0).sum()
    }

    /// The number of new and changed entries that are not in the base.
    pub fn overlay_len(&self) -> usize {
        self.read().segments().map(|segment| segment.delta.len()).sum()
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
        let mut paths: Vec<_> = inner.segs.iter().map(|segment| segment.as_ref().map(Segment::paths)).collect();
        for hit in &hits {
            let Some(paths) = paths.get_mut(usize::from(hit.seg)).and_then(Option::as_mut) else { continue };
            let entry = inner.seg(hit.seg).candidate(hit, paths);
            if hit.typo {
                found.typos.push((entry, hit.score));
            } else {
                found.entries.push(entry);
            }
        }
        found
    }

    /// Merges the changes of every volume that has some into a new base, in
    /// private memory. The next save writes it to a file.
    pub fn compact(&self) -> Option<Compaction> {
        let _saving = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        self.compact_segments(|_| true)
    }

    /// `compact` for some segments. The caller holds `saving`.
    fn compact_segments(&self, wanted: impl Fn(&Segment) -> bool) -> Option<Compaction> {
        let mut done = None;
        for frozen in self.freeze(|segment| wanted(segment) && !segment.delta.is_empty()) {
            let started = Instant::now();
            let base = match frozen.merged() {
                Ok(base) => base,
                Err(error) => {
                    self.damaged.store(true, AtomicOrdering::Release);
                    eprintln!("[Prism Catalog] cannot merge the changes: {error}");
                    continue;
                }
            };
            let (kept, build) = (base.entries() - 1, started.elapsed());
            let locked = Instant::now();
            let mut inner = self.write();
            let Some(old) = inner.renew(&frozen, base) else { continue };
            // The files do not have this base. A save writes new ones.
            inner.on_disk = None;
            drop(inner);
            let done = done.get_or_insert_with(Compaction::default);
            done.kept += kept;
            done.dropped += frozen.entries() - 1 - kept;
            done.build += build;
            done.locked += locked.elapsed();
            drop(old);
            self.dirty.store(true, AtomicOrdering::Release);
        }
        self.write().thaw();
        done
    }

    /// Copies of the wanted segments, to read them without a lock. From now on
    /// all their changes are kept, until `Inner::renew` or `Inner::thaw`. What
    /// the next save needs stays, so a merge that fails changes nothing.
    fn freeze(&self, wanted: impl Fn(&Segment) -> bool) -> Vec<Segment> {
        let mut inner = self.write();
        let segments = inner.segs.iter_mut().flatten().filter(|segment| wanted(segment));
        segments
            .map(|segment| {
                segment.pending.since_freeze = Some(Vec::new());
                segment.frozen()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod review_tests;
