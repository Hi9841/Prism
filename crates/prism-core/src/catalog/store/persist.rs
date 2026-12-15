//! Failure-safe snapshot persistence for `FileStore`.
//!
//! Production persistence (`save_and_map_in` / `load_fast_in`) uses immutable
//! generation files (`file-index.<pid>-<gen>.bin`) published via an atomic
//! `file-index.current` pointer file:
//! - Live segments are NEVER dropped before the replacement generation is
//!   written, synced, and mapped.
//! - Each save streams once under a shared read lock (no write-lock retry loops);
//!   if concurrent mutations arrive during streaming, live state is kept intact
//!   and `dirty` stays set for the next save.
//! - Swapped segments match live slots by `volume_id`, never by position.
//! - Legacy `file-index.bin` files are seamlessly loaded when `file-index.current`
//!   is absent and retired after the first generation save.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::Duration;

use super::{FileStore, Inner, Segment, VolumeSlot};
use crate::catalog::snapshot;

pub const SNAPSHOT_FILE: &str = "file-index.bin";
pub const SNAPSHOT_CURRENT_FILE: &str = "file-index.current";
const SNAPSHOT_GEN_PREFIX: &str = "file-index.";
const SNAPSHOT_GEN_SUFFIX: &str = ".bin";

static GENERATION_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_generation_name() -> String {
    let gen_id = GENERATION_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    format!("{SNAPSHOT_GEN_PREFIX}{}-{gen_id}{SNAPSHOT_GEN_SUFFIX}", std::process::id())
}

fn is_valid_snapshot_filename(name: &str) -> bool {
    if name.is_empty() || name.contains(['\\', '/', ':']) || name.contains("..") {
        return false;
    }
    name == SNAPSHOT_FILE
        || (name.starts_with(SNAPSHOT_GEN_PREFIX) && name.ends_with(SNAPSHOT_GEN_SUFFIX))
}

/// Resolves the active snapshot file in `dir`: checks `file-index.current`
/// first, then falls back to legacy `file-index.bin`.
pub fn active_snapshot_path(dir: &Path) -> Option<PathBuf> {
    let pointer = dir.join(SNAPSHOT_CURRENT_FILE);
    if let Ok(text) = std::fs::read_to_string(&pointer) {
        let name = text.trim();
        if is_valid_snapshot_filename(name) {
            let candidate = dir.join(name);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    let legacy = dir.join(SNAPSHOT_FILE);
    legacy.exists().then_some(legacy)
}

/// Returns `true` if `dir` contains any snapshot pointer or legacy snapshot file.
pub fn has_snapshot_in(dir: &Path) -> bool {
    dir.join(SNAPSHOT_CURRENT_FILE).exists() || dir.join(SNAPSHOT_FILE).exists()
}

/// Best-effort deletion of retired `file-index.*.bin` and legacy `file-index.bin`
/// files in `dir`, keeping `keep` (and any file still locked by another handle).
fn prune_stale_generations(dir: &Path, keep: &Path) {
    let keep_name = keep.file_name();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        if Some(name_os.as_os_str()) == keep_name {
            continue;
        }
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if is_valid_snapshot_filename(name) {
            let _ = std::fs::remove_file(entry.path());
        }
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
    /// Streams one immutable generation file into `dir`, opens and maps it
    /// while live segments stay intact, atomically updates `file-index.current`,
    /// swaps live segments to the new mapping if no concurrent mutations arrived,
    /// and deletes retired generation files after dropping old mappings.
    pub fn save_and_map_in(&self, dir: &Path) -> Result<(PathBuf, u64), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("create snapshot folder: {e}"))?;
        let gen_name = next_generation_name();
        let gen_path = dir.join(&gen_name);

        let seq_before = self.mutation_seq.load(AtomicOrdering::Acquire);
        self.dirty.store(false, AtomicOrdering::Release);

        let (written, snapshot_meta) = {
            let inner = self.read();
            let segments: Vec<&Segment> = inner.segments().collect();
            let meta: HashMap<String, (usize, bool)> = segments
                .iter()
                .map(|seg| (seg.meta.volume_id.clone(), (seg.deleted, seg.all_ancestors_live)))
                .collect();
            (snapshot::write_stream(&gen_path, &segments), meta)
        };
        let bytes = match written {
            Ok(bytes) => bytes,
            Err(error) => {
                let _ = std::fs::remove_file(&gen_path);
                self.dirty.store(true, AtomicOrdering::Release);
                return Err(error);
            }
        };

        let fresh_segments = match snapshot::read_fast(&gen_path) {
            Ok(segs) => segs,
            Err(error) => {
                let _ = std::fs::remove_file(&gen_path);
                self.dirty.store(true, AtomicOrdering::Release);
                return Err(error);
            }
        };

        let pointer = dir.join(SNAPSHOT_CURRENT_FILE);
        if let Err(error) = crate::win32::write_atomic_synced(&pointer, gen_name.as_bytes()) {
            drop(fresh_segments);
            let _ = std::fs::remove_file(&gen_path);
            self.dirty.store(true, AtomicOrdering::Release);
            return Err(error.to_string());
        }

        let (old_segs, swapped) = {
            let mut inner = self.write();
            if self.mutation_seq.load(AtomicOrdering::Acquire) != seq_before {
                // Mutations arrived while streaming: keep the live segments
                // untouched and mark dirty so the next save persists them.
                (Vec::new(), false)
            } else {
                let old = self.swap_mapped_segments(
                    &mut inner,
                    fresh_segments,
                    &snapshot_meta,
                    gen_path.clone(),
                );
                (old, true)
            }
        };

        if swapped {
            drop(old_segs);
            prune_stale_generations(dir, &gen_path);
        } else {
            self.dirty.store(true, AtomicOrdering::Release);
        }
        Ok((gen_path, bytes))
    }

    /// Sub-millisecond startup load of the active snapshot generation in `dir`.
    /// Returns the loaded store and the exact mapped file path for background
    /// `verify_snapshot`.
    pub fn load_fast_in(dir: &Path) -> Result<(FileStore, PathBuf), String> {
        let path = active_snapshot_path(dir).ok_or_else(|| "no snapshot file".to_string())?;
        let store = Self::load_fast(&path)?;
        prune_stale_generations(dir, &path);
        Ok((store, path))
    }

    /// Streams the snapshot to a unique temp file and atomically replaces `path`
    /// without remapping the live store. If this store already maps `path`,
    /// switches live segments through the new file safely without ever leaving
    /// the live catalog empty.
    pub fn save(&self, path: &Path) -> Result<u64, String> {
        self.save_to_path(path, false)
    }

    /// Streams the snapshot to `path` and switches all live segments to
    /// zero-copy memory-mapped backing on `path`. Never drops live segments
    /// before a usable mapped replacement exists.
    pub fn save_and_map(&self, path: &Path) -> Result<u64, String> {
        self.save_to_path(path, true)
    }

    fn save_to_path(&self, path: &Path, remap: bool) -> Result<u64, String> {
        let seq_before = self.mutation_seq.load(AtomicOrdering::Acquire);
        self.dirty.store(false, AtomicOrdering::Release);
        let temp = crate::win32::unique_temp_path(path);

        let (written, mapped_same, snapshot_meta) = {
            let inner = self.read();
            let segments: Vec<&Segment> = inner.segments().collect();
            let meta: HashMap<String, (usize, bool)> = segments
                .iter()
                .map(|seg| (seg.meta.volume_id.clone(), (seg.deleted, seg.all_ancestors_live)))
                .collect();
            let same = inner.mapped_path.as_deref() == Some(path);
            (snapshot::write_stream(&temp, &segments), same, meta)
        };
        let bytes = match written {
            Ok(bytes) => bytes,
            Err(error) => {
                let _ = std::fs::remove_file(&temp);
                self.dirty.store(true, AtomicOrdering::Release);
                return Err(error);
            }
        };

        if !remap && !mapped_same {
            return match replace_file_retry(&temp, path) {
                Ok(()) => Ok(bytes),
                Err(error) => {
                    let _ = std::fs::remove_file(&temp);
                    self.dirty.store(true, AtomicOrdering::Release);
                    Err(error)
                }
            };
        }

        if !mapped_same {
            // `path` is not currently mapped by this store, so replace it while
            // live segments stay intact, then open and swap.
            if let Err(error) = replace_file_retry(&temp, path) {
                let _ = std::fs::remove_file(&temp);
                self.dirty.store(true, AtomicOrdering::Release);
                return Err(error);
            }
            let fresh_segments = match snapshot::read_fast(path) {
                Ok(segs) => segs,
                Err(error) => {
                    self.dirty.store(true, AtomicOrdering::Release);
                    return Err(error);
                }
            };
            let (old_segs, swapped) = {
                let mut inner = self.write();
                if self.mutation_seq.load(AtomicOrdering::Acquire) != seq_before {
                    (Vec::new(), false)
                } else {
                    let old = self.swap_mapped_segments(
                        &mut inner,
                        fresh_segments,
                        &snapshot_meta,
                        path.to_path_buf(),
                    );
                    (old, true)
                }
            };
            drop(old_segs);
            if !swapped {
                self.dirty.store(true, AtomicOrdering::Release);
            }
            return Ok(bytes);
        }

        // Replacing our own mapped single file on Windows: first map `&temp` and
        // swap live segments onto `&temp` so `path` is released while the catalog
        // stays 100% live, then copy `&temp` onto `path` and re-anchor on `path`.
        let temp_segments = match snapshot::read_fast(&temp) {
            Ok(segs) => segs,
            Err(error) => {
                let _ = std::fs::remove_file(&temp);
                self.dirty.store(true, AtomicOrdering::Release);
                return Err(error);
            }
        };
        let (old_segs, seq_after_temp) = {
            let mut inner = self.write();
            if self.mutation_seq.load(AtomicOrdering::Acquire) != seq_before {
                self.dirty.store(true, AtomicOrdering::Release);
                drop(inner);
                drop(temp_segments);
                let _ = std::fs::remove_file(&temp);
                return Err("save deferred by concurrent updates".into());
            }
            let old = self.swap_mapped_segments(
                &mut inner,
                temp_segments,
                &snapshot_meta,
                temp.clone(),
            );
            (old, self.mutation_seq.load(AtomicOrdering::Acquire))
        };
        // Drop old mappings so Windows unlocks `path`. Live store now reads `&temp`.
        drop(old_segs);

        let stage = crate::win32::unique_temp_path(path);
        let replaced = std::fs::copy(&temp, &stage)
            .map_err(|e| format!("copy snapshot: {e}"))
            .and_then(|_| replace_file_retry(&stage, path));
        if let Err(error) = replaced {
            let _ = std::fs::remove_file(&stage);
            self.dirty.store(true, AtomicOrdering::Release);
            return Err(error);
        }

        let final_segments = match snapshot::read_fast(path) {
            Ok(segs) => segs,
            Err(error) => {
                self.dirty.store(true, AtomicOrdering::Release);
                return Err(error);
            }
        };
        let (old_temp_segs, reanchored) = {
            let mut inner = self.write();
            if self.mutation_seq.load(AtomicOrdering::Acquire) != seq_after_temp {
                (Vec::new(), false)
            } else {
                let old = self.swap_mapped_segments(
                    &mut inner,
                    final_segments,
                    &snapshot_meta,
                    path.to_path_buf(),
                );
                (old, true)
            }
        };
        if reanchored {
            drop(old_temp_segs);
            let _ = std::fs::remove_file(&temp);
        } else {
            self.dirty.store(true, AtomicOrdering::Release);
        }
        Ok(bytes)
    }

    /// Replaces live segments with `fresh_segments`, matching existing slots by
    /// `volume_id` rather than positional zip so volume ordering can never mismatch.
    fn swap_mapped_segments(
        &self,
        inner: &mut Inner,
        fresh_segments: Vec<Segment>,
        snapshot_meta: &HashMap<String, (usize, bool)>,
        mapped_path: PathBuf,
    ) -> Vec<Option<Segment>> {
        let old_segs = std::mem::take(&mut inner.segs);
        let mut slot_by_vol: HashMap<String, VolumeSlot> = HashMap::new();
        for seg in old_segs.iter().flatten() {
            slot_by_vol.insert(seg.meta.volume_id.clone(), seg.slot);
        }
        let max_slot = slot_by_vol
            .values()
            .map(|&s| usize::from(s) + 1)
            .max()
            .unwrap_or(0)
            .max(fresh_segments.len());
        inner.segs.resize_with(max_slot, || None);

        for mut seg in fresh_segments {
            let slot = slot_by_vol
                .get(&seg.meta.volume_id)
                .copied()
                .unwrap_or_else(|| {
                    let free = inner.segs.iter().position(Option::is_none).unwrap_or_else(|| {
                        inner.segs.push(None);
                        inner.segs.len() - 1
                    });
                    VolumeSlot::try_from(free).expect("fewer than 65536 volumes")
                });
            let (deleted, all_ancestors_live) = snapshot_meta
                .get(&seg.meta.volume_id)
                .copied()
                .unwrap_or((0, false));
            seg.slot = slot;
            // Fresh id invalidates any concurrent compaction whose base/log no longer match.
            seg.id = self.new_id();
            seg.deleted = deleted;
            seg.all_ancestors_live = all_ancestors_live;
            inner.segs[usize::from(slot)] = Some(seg);
        }
        inner.mapped_path = Some(mapped_path);
        self.bump_mutation();
        old_segs
    }

    /// Maps and fully verifies a v6 snapshot file with zero heap copies of the base arrays.
    pub fn load(path: &Path) -> Result<FileStore, String> {
        let segments = snapshot::read(path)?;
        Self::from_loaded_segments(path, segments)
    }

    /// Sub-millisecond cold startup load: validates header, volume count,
    /// metadata, `len_offsets`, section alignment/bounds, and trailer without
    /// faulting payload pages. Pair with asynchronous `verify_snapshot`.
    pub fn load_fast(path: &Path) -> Result<FileStore, String> {
        let segments = snapshot::read_fast(path)?;
        Self::from_loaded_segments(path, segments)
    }

    /// Runs full CRC32, UTF-8, and structural verification on `path` using a
    /// temporary mapping that is immediately unmapped on return.
    pub fn verify_snapshot(path: &Path) -> Result<(), String> {
        snapshot::verify_file(path)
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
}
