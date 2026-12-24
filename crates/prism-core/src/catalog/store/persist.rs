//! Saves and loads a `FileStore`.
//!
//! In the data folder:
//! - `file-index.<pid>-<n>.bin`: a snapshot (`catalog::snapshot`). It never
//!   changes after it is published.
//! - `file-index.<pid>-<n>.log`: the changes after that snapshot (`log`).
//! - `file-index.current`: the name of the snapshot to load.
//!
//! `save_in` adds the new changes to the log: a few KB. When the overlay or
//! the log is large, or the bases are not the ones of the snapshot, it writes a
//! new snapshot. It merges and writes that from copies, without a lock, so
//! searches and changes go on. Then the live segments switch to the new file.
//!
//! A stop at any point leaves a state that loads:
//! - in the middle of a log frame: the frames before it count;
//! - before `file-index.current` is replaced: the old snapshot and its log;
//! - after that: the new snapshot. Its log does not exist yet, and the log of
//!   the old one is ignored, by its name and by the id in its header.
//!
//! The journal gives the changes after the loaded cursor again.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use super::{log, FileStore, Inner, Segment, VolumeSlot, MAX_OVERLAY};
use crate::catalog::snapshot;

/// The snapshot of Prism 1.0.29 to 1.0.31.
pub const SNAPSHOT_FILE: &str = "file-index.bin";
pub const SNAPSHOT_CURRENT_FILE: &str = "file-index.current";
const PREFIX: &str = "file-index.";
/// A longer log makes a save write a new snapshot. `MAX_OVERLAY` changes take
/// about 3 MB; a log is longer when the same files change again and again.
const MAX_LOG_BYTES: u64 = 8 << 20;

/// What the files hold that the live segments map.
pub(super) struct OnDisk {
    snapshot: PathBuf,
    id: u64,
    /// The good part of the log.
    log_len: u64,
}

/// What a save wrote.
#[derive(Clone, Debug)]
pub struct Saved {
    pub snapshot: PathBuf,
    pub bytes: u64,
    /// A new snapshot, not an addition to the log.
    pub full: bool,
}

fn log_of(snapshot: &Path) -> PathBuf {
    snapshot.with_extension("log")
}

/// A name and an id that no other save has.
fn next_generation() -> (String, u64) {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let (process, count) = (std::process::id(), COUNTER.fetch_add(1, AtomicOrdering::Relaxed));
    let now = UNIX_EPOCH.elapsed().map_or(0, |time| time.as_nanos() as u64);
    (format!("{PREFIX}{process}-{count}.bin"), (now ^ u64::from(process) << 40 ^ count).max(1))
}

fn is_index_file(name: &str) -> bool {
    let plain = !name.contains(['\\', '/', ':']) && !name.contains("..");
    plain && name.starts_with(PREFIX) && (name.ends_with(".bin") || name.ends_with(".log"))
}

/// The snapshot to load from `dir`.
pub fn active_snapshot_path(dir: &Path) -> Option<PathBuf> {
    let current = std::fs::read_to_string(dir.join(SNAPSHOT_CURRENT_FILE)).ok();
    let named = current.as_deref().map(str::trim).filter(|name| is_index_file(name)).map(|name| dir.join(name));
    named.into_iter().chain([dir.join(SNAPSHOT_FILE)]).find(|path| path.exists())
}

/// Returns `true` if `dir` contains any snapshot pointer or legacy snapshot file.
pub fn has_snapshot_in(dir: &Path) -> bool {
    dir.join(SNAPSHOT_CURRENT_FILE).exists() || dir.join(SNAPSHOT_FILE).exists()
}

/// Deletes the index files in `dir` other than `snapshot` and its log. A file
/// that is still mapped stays until the next time.
fn remove_old_files(dir: &Path, snapshot: &Path) {
    let keep = [snapshot.to_path_buf(), log_of(snapshot)];
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = entry.file_name().to_str().is_some_and(is_index_file) && !keep.contains(&entry.path());
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

impl Inner {
    /// The files in `dir` that the next changes can be added to.
    fn log_in(&self, dir: &Path) -> Option<&OnDisk> {
        let small = |segment: &Segment| segment.delta.len() <= MAX_OVERLAY && !segment.has_many_hidden();
        self.on_disk
            .as_ref()
            .filter(|files| files.snapshot.parent() == Some(dir) && files.log_len <= MAX_LOG_BYTES)
            .filter(|_| self.segments().all(small))
    }

    /// Log frames of the changes since the last save. They count as saved now.
    fn take_frames(&mut self) -> Vec<u8> {
        let mut frames = Vec::new();
        for (volume, segment) in self.segs.iter_mut().flatten().enumerate() {
            let cursor = (segment.meta.journal_id, segment.meta.next_usn);
            let changes = std::mem::take(&mut segment.pending.changes);
            if changes.is_empty() && cursor == segment.pending.saved {
                continue;
            }
            segment.pending.saved = cursor;
            let (journal_id, next_usn) = cursor;
            log::Frame { volume: volume as u32, journal_id, next_usn, changes: &changes }.put(&mut frames);
        }
        frames
    }
}

impl FileStore {
    /// Saves what changed since the last save, in the cheapest way.
    pub fn save_in(&self, dir: &Path) -> Result<Saved, String> {
        let _saving = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(saved) = self.add_to_log(dir) {
            return Ok(saved);
        }
        self.write_snapshot_in(dir)
    }

    /// Writes a new snapshot of everything into `dir` and maps it. Returns its
    /// path and length.
    pub fn save_and_map_in(&self, dir: &Path) -> Result<(PathBuf, u64), String> {
        let _saving = self.saving.lock().unwrap_or_else(|e| e.into_inner());
        self.write_snapshot_in(dir).map(|saved| (saved.snapshot, saved.bytes))
    }

    /// `None`: a new snapshot is needed.
    fn add_to_log(&self, dir: &Path) -> Option<Saved> {
        let (snapshot, id, log_len, frames) = {
            let mut inner = self.write();
            let files = inner.log_in(dir)?;
            let (snapshot, id, log_len) = (files.snapshot.clone(), files.id, files.log_len);
            self.dirty.store(false, AtomicOrdering::Release);
            (snapshot, id, log_len, inner.take_frames())
        };
        if frames.is_empty() {
            return Some(Saved { snapshot, bytes: 0, full: false });
        }
        let added = log::append(&log_of(&snapshot), id, log_len, &frames);
        let mut inner = self.write();
        // A volume can be new since the lock above. Then the files are not
        // those of the live segments any more.
        let files = inner.on_disk.as_mut()?;
        match added {
            Ok(log_len) => {
                files.log_len = log_len;
                Some(Saved { snapshot, bytes: frames.len() as u64, full: false })
            }
            Err(error) => {
                eprintln!("[Prism Catalog] {error}; writing a new snapshot");
                // The changes of the frames are only in the live segments now.
                inner.on_disk = None;
                None
            }
        }
    }

    /// The caller holds `saving`.
    fn write_snapshot_in(&self, dir: &Path) -> Result<Saved, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("create snapshot folder: {e}"))?;
        // Another process with this process id can have left a file.
        let (path, name, id) = std::iter::repeat_with(next_generation)
            .map(|(name, id)| (dir.join(&name), name, id))
            .find(|(path, ..)| !path.exists())
            .ok_or("no free snapshot name")?;
        self.dirty.store(false, AtomicOrdering::Release);
        // The pending changes start again for the new file: until it is there,
        // nothing can be added to the log of the old one.
        self.write().on_disk = None;
        let frozen = self.freeze(|_| true);
        let written = write_snapshot(&path, id, &frozen).and_then(|bytes| {
            let mapped = snapshot::read(&path)?.volumes;
            let current = dir.join(SNAPSHOT_CURRENT_FILE);
            crate::win32::write_atomic_synced(&current, name.as_bytes()).map_err(|error| error.to_string())?;
            Ok((bytes, mapped))
        });
        let (bytes, mapped) = written.inspect_err(|_| {
            for segment in self.write().segs.iter_mut().flatten() {
                segment.pending = Default::default();
            }
            let _ = std::fs::remove_file(&path);
            self.dirty.store(true, AtomicOrdering::Release);
        })?;

        let mut old = Vec::with_capacity(frozen.len());
        {
            let mut inner = self.write();
            for (frozen, (_, base)) in frozen.iter().zip(mapped) {
                old.extend(inner.renew(frozen, Arc::new(base)));
            }
            // Changes since `freeze` are in the pending list again.
            let behind = inner.segments().any(|segment| !segment.pending.changes.is_empty());
            // The log can follow when the file has the live volumes, in order.
            let same = inner.segments().map(|segment| segment.id).eq(frozen.iter().map(|segment| segment.id));
            if same {
                inner.on_disk = Some(OnDisk { snapshot: path.clone(), id, log_len: 0 });
            }
            if behind || !same {
                self.dirty.store(true, AtomicOrdering::Release);
            }
        }
        // Without the old mappings the old files can go.
        drop((old, frozen));
        remove_old_files(dir, &path);
        Ok(Saved { snapshot: path, bytes, full: true })
    }

    /// Loads the active snapshot of `dir` and its change log. It reads the
    /// table of the snapshot only, so the caller lets `verify_snapshot` check
    /// the returned path in the background.
    pub fn load_fast_in(dir: &Path) -> Result<(FileStore, PathBuf), String> {
        let path = active_snapshot_path(dir).ok_or("no snapshot file")?;
        let store = Self::load_fast(&path)?;
        remove_old_files(dir, &path);
        Ok((store, path))
    }

    /// Loads a snapshot file and its change log. See `load_fast_in`.
    pub fn load_fast(path: &Path) -> Result<FileStore, String> {
        let file = snapshot::read(path)?;
        let store = FileStore::new();
        // The arrays of a file in an old format are private memory now.
        let converted = file.id == 0;
        let mut inner = store.write();
        for (slot, (meta, base)) in file.volumes.into_iter().enumerate() {
            let mut segment = Segment::new(store.new_id(), meta, Arc::new(base));
            segment.slot = VolumeSlot::try_from(slot).map_err(|_| "too many volumes")?;
            inner.segs.push(Some(segment));
        }
        if !converted {
            let log_len = log::read(&log_of(path), file.id, |frame| {
                let Some(segment) = inner.segs.get_mut(frame.volume as usize).and_then(Option::as_mut) else {
                    return;
                };
                let mut rest = frame.changes;
                while let Some(change) = log::take_change(&mut rest) {
                    segment.apply(&change);
                }
                (segment.meta.journal_id, segment.meta.next_usn) = (frame.journal_id, frame.next_usn);
            });
            inner.on_disk = Some(OnDisk { snapshot: path.to_path_buf(), id: file.id, log_len });
            for segment in inner.segs.iter_mut().flatten() {
                segment.pending.on = true;
                segment.pending.saved = (segment.meta.journal_id, segment.meta.next_usn);
            }
        }
        drop(inner);
        store.dirty.store(converted, AtomicOrdering::Release);
        Ok(store)
    }

    /// `load_fast` of a snapshot that is checked first.
    pub fn load(path: &Path) -> Result<FileStore, String> {
        snapshot::verify_file(path)?;
        Self::load_fast(path)
    }

    /// Reads the whole snapshot file and checks it. (The change log is checked
    /// frame by frame when it is loaded.)
    pub fn verify_snapshot(path: &Path) -> Result<(), String> {
        // A save can have replaced the file since the start.
        if !path.exists() {
            return Ok(());
        }
        snapshot::verify_file(path)
    }

    /// Writes a snapshot of everything to a new file. The live store does not
    /// map it, and the next `save_in` does not follow it.
    pub fn save(&self, path: &Path) -> Result<u64, String> {
        let frozen: Vec<Segment> = self.read().segments().map(Segment::frozen).collect();
        write_snapshot(path, next_generation().1, &frozen)
    }
}

/// Merges the segments and writes them to a new file. Returns its length.
fn write_snapshot(path: &Path, id: u64, segments: &[Segment]) -> Result<u64, String> {
    let bases = segments.iter().map(Segment::merged).collect::<Result<Vec<_>, _>>()?;
    let volumes: Vec<_> = segments.iter().map(|segment| &segment.meta).zip(bases.iter().map(Arc::as_ref)).collect();
    snapshot::write(path, id, &volumes)
}
