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
//! A save that fails changes nothing: the old snapshot and its log go on, and
//! the changes stay in the list for the next save (`Pending`).
//!
//! The journal gives the changes after the loaded cursor again.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use super::{log, Base, FileStore, Inner, Segment, VolumeSlot, MAX_OVERLAY};
use crate::catalog::snapshot;

/// The snapshot of Prism 1.0.29 to 1.0.31.
pub const SNAPSHOT_FILE: &str = "file-index.bin";
pub const SNAPSHOT_CURRENT_FILE: &str = "file-index.current";
const PREFIX: &str = "file-index.";
/// A longer log makes a save write a new snapshot. `MAX_OVERLAY` changes take
/// about 3 MB; a log is longer when the same files change again and again.
pub(super) const MAX_LOG_BYTES: u64 = 8 << 20;
/// The pauses before the pointer file is replaced again: a virus scanner or a
/// backup can hold it for a moment.
const POINTER_RETRIES_MS: [u64; 4] = [10, 20, 30, 40];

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

/// Replaces `file-index.current` in one step.
fn write_pointer(dir: &Path, name: &str) -> Result<(), String> {
    let write = || crate::win32::write_atomic_synced(&dir.join(SNAPSHOT_CURRENT_FILE), name.as_bytes());
    let mut written = write();
    for pause in POINTER_RETRIES_MS {
        if written.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(pause));
        written = write();
    }
    written.map_err(|error| format!("replace {SNAPSHOT_CURRENT_FILE}: {error}"))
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

/// The next start builds the index again. The live store goes on.
pub fn forget_snapshot_in(dir: &Path) {
    for name in [SNAPSHOT_CURRENT_FILE, SNAPSHOT_FILE] {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

/// Deletes the index files in `dir` other than `snapshot` and its log, and what
/// a stop during `write_pointer` left. A file that is still mapped stays until
/// the next time.
fn remove_old_files(dir: &Path, snapshot: &Path) {
    let keep = [snapshot.to_path_buf(), log_of(snapshot)];
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let temporary = |name: &str| name.starts_with(SNAPSHOT_CURRENT_FILE) && name.ends_with(".tmp");
        let ours = |name: &str| is_index_file(name) || temporary(name);
        let old = entry.file_name().to_str().is_some_and(ours) && !keep.contains(&entry.path());
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

impl Inner {
    /// The files in `dir` that the next changes can be added to.
    fn log_in(&self, dir: &Path) -> Option<&OnDisk> {
        let small = |segment: &Segment| {
            segment.pending.on && segment.delta.len() <= MAX_OVERLAY && !segment.has_many_hidden()
        };
        self.on_disk
            .as_ref()
            .filter(|files| files.snapshot.parent() == Some(dir) && files.log_len <= MAX_LOG_BYTES)
            .filter(|_| self.segments().all(small))
    }

    /// Log frames of the changes since the last save.
    fn frames(&self) -> Frames {
        let mut frames = Frames::default();
        for (volume, segment) in self.segments().enumerate() {
            let (journal_id, next_usn) = (segment.meta.journal_id, segment.meta.next_usn);
            let changes = &segment.pending.changes[..];
            if changes.is_empty() && (journal_id, next_usn) == segment.pending.saved {
                continue;
            }
            log::Frame { volume: volume as u32, journal_id, next_usn, changes }.put(&mut frames.bytes);
            frames.of.push((segment.id, changes.len(), (journal_id, next_usn)));
        }
        frames
    }

    /// The log has these frames now.
    fn frames_are_saved(&mut self, frames: &Frames) {
        for &(id, length, cursor) in &frames.of {
            let segment = self.segs.iter_mut().flatten().find(|segment| segment.id == id);
            // With `on` off the list is empty, and a new snapshot comes next.
            if let Some(pending) = segment.map(|segment| &mut segment.pending).filter(|pending| pending.on) {
                pending.changes = pending.changes.split_off(length);
                pending.saved = cursor;
            }
        }
    }
}

#[derive(Default)]
struct Frames {
    bytes: Vec<u8>,
    /// Per frame: the segment, the length of its changes, and the cursor.
    of: Vec<(u64, usize, (u64, i64))>,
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
            let inner = self.write();
            let files = inner.log_in(dir)?;
            self.dirty.store(false, AtomicOrdering::Release);
            (files.snapshot.clone(), files.id, files.log_len, inner.frames())
        };
        let bytes = frames.bytes.len() as u64;
        if bytes == 0 {
            return Some(Saved { snapshot, bytes, full: false });
        }
        match log::append(&log_of(&snapshot), id, log_len, &frames.bytes) {
            Ok(log_len) => {
                let mut inner = self.write();
                inner.frames_are_saved(&frames);
                // A volume can be new since the lock above. Then the files are
                // not those of the live segments any more.
                inner.on_disk.as_mut()?.log_len = log_len;
                Some(Saved { snapshot, bytes, full: false })
            }
            Err(error) => {
                eprintln!("[Prism Catalog] {error}; writing a new snapshot");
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
        // While this runs, `None` tells that a volume came or went.
        let before = self.write().on_disk.take();
        let frozen = self.freeze(|_| true);
        let written = merge_all(&frozen)
            .inspect_err(|_| self.damaged.store(true, AtomicOrdering::Release))
            .and_then(|bases| write_snapshot(&path, id, &frozen, &bases))
            .and_then(|bytes| Ok((bytes, snapshot::read(&path)?.volumes)))
            .and_then(|written| write_pointer(dir, &name).map(|()| written));
        let (bytes, mapped) = written.inspect_err(|_| {
            let mut inner = self.write();
            inner.thaw();
            // The old snapshot and its log are as good as before.
            if inner.is_same_as(&frozen) {
                inner.on_disk = before;
            }
            drop(inner);
            let _ = std::fs::remove_file(&path);
            self.dirty.store(true, AtomicOrdering::Release);
        })?;

        let mut old = Vec::with_capacity(frozen.len());
        {
            let mut inner = self.write();
            for (frozen, (_, base)) in frozen.iter().zip(mapped) {
                old.extend(inner.renew(frozen, Arc::new(base)));
            }
            inner.thaw();
            // Changes since `freeze` are in the pending list again.
            let behind = inner.segments().any(|segment| !segment.pending.changes.is_empty());
            // The log can follow when the live segments map the file, in order.
            let same = old.len() == frozen.len() && inner.is_same_as(&frozen);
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
            let log_len = log::read(&log_of(path), file.id, |frame, changes| {
                let Some(segment) = inner.segs.get_mut(frame.volume as usize).and_then(Option::as_mut) else {
                    return;
                };
                changes.iter().for_each(|change| {
                    segment.apply(change);
                });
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
    ///
    /// A file that is gone is no error: a save has replaced it since the start,
    /// and that save checked it before it used it (`Segment::merged`).
    pub fn verify_snapshot(path: &Path) -> Result<(), String> {
        if !path.exists() {
            return Ok(());
        }
        snapshot::verify_file(path)
    }

    /// Writes a snapshot of everything to a new file. The live store does not
    /// map it, and the next `save_in` does not follow it.
    pub fn save(&self, path: &Path) -> Result<u64, String> {
        let frozen: Vec<Segment> = self.read().segments().map(Segment::frozen).collect();
        write_snapshot(path, next_generation().1, &frozen, &merge_all(&frozen)?)
    }
}

fn merge_all(segments: &[Segment]) -> Result<Vec<Arc<Base>>, String> {
    segments.iter().map(Segment::merged).collect()
}

/// Writes the merged segments to a new file. Returns its length.
fn write_snapshot(path: &Path, id: u64, segments: &[Segment], bases: &[Arc<Base>]) -> Result<u64, String> {
    let volumes: Vec<_> = segments.iter().map(|segment| &segment.meta).zip(bases.iter().map(Arc::as_ref)).collect();
    snapshot::write(path, id, &volumes)
}
