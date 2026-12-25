//! The file index: one in-memory `FileStore` (`store.rs`), fed by a walk of
//! each volume (`walk.rs`) and by the NTFS change journal (`journal.rs`), and
//! saved to a snapshot file (`snapshot.rs`).
//!
//! Threads:
//! - `warm` runs one async task. It loads the snapshot, looks for new and gone
//!   volumes, starts or stops one volume thread for each, and saves the
//!   snapshot when the store changed.
//! - One OS thread per volume. A journal volume builds (or catches up from
//!   its checkpoint), then reads the journal when a name changed on the volume.
//!   A walk volume walks at start and again every 30 minutes or less often. A
//!   volume thread owns all writes to its volume in the store, so no two threads
//!   change one volume.
//! - Searches run on the blocking pool and only read the store.

pub mod exclusions;
pub mod feed;
pub mod journal;
pub mod search;
pub mod snapshot;
pub mod store;
pub mod types;
pub mod volume;
pub mod walk;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures,
    FOLDERID_Profile, FOLDERID_Videos,
};

pub use types::{
    FileSearchError, FileSearchErrorKind, FileSearchResponse, QuickAccessEntry, VolumeCoverage,
    VolumeInfo, VolumeState,
};

use self::exclusions::Exclusions;
use self::feed::VolumeDisk;
use self::journal::{journal_continuity, JournalContinuity, JournalError, JournalVolume};
use self::store::{
    has_snapshot_in, FileStore, FolderAt, FsChange, FsNode, ListChange, VolumeBackend, VolumeMeta, VolumeSlot,
};
use self::types::JournalCheckpoint;
use self::volume::{Discovery, NameWatch, StopSignal, Wake};
use self::walk::{FolderReader, WalkOptions};

/// The pause between two looks for new and gone volumes (`Discovery` says when
/// a look costs more than one system call) and for a snapshot that is due.
const VOLUME_DISCOVERY_INTERVAL: Duration = Duration::from_secs(15);
/// A volume with no journal is walked again this often while it is mounted.
const WALK_VOLUME_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// A walk volume whose walk failed tries again after this time, then after
/// twice the time, and so on.
const WALK_RETRY_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// The longest pause between two walks.
const WALK_INTERVAL_MAX: Duration = Duration::from_secs(12 * 60 * 60);
/// The pause after a walk is at least this many times the walk: a large network
/// drive is not read all day.
const WALK_REST_FACTOR: u32 = 50;
/// Changes are saved at most this often. A save adds them to the change log:
/// a few KB, with no lock while it writes (see `store::persist`).
const SAVE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// A journal cursor that moved with no entry change is saved this often.
const QUIET_SAVE_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// After a walk the whole index is private memory. A save moves it to a mapped
/// file, so it comes this soon.
const OWNED_BASE_SAVE_INTERVAL: Duration = Duration::from_secs(60);
/// So much of the index in private memory is worth that early save. New and
/// changed entries (about 120 bytes each) do not count: they stay there anyway.
const OWNED_BASE_BYTES: usize = 1024 * 1024;
/// After a save that failed, the next one waits twice as long each time, up to
/// this. On a full disk each try writes many MB before it fails.
const FAILED_SAVE_INTERVAL_MAX: Duration = Duration::from_secs(60 * 60);
/// The reader gives its cursor to the store at most this often when no
/// change comes with it.
const CURSOR_PUBLISH_GAP: Duration = Duration::from_secs(5);
/// The time between two reads of a journal while names change: the most that a
/// new file waits until a search finds it.
const READ_GAP: Duration = Duration::from_secs(1);
/// The pause between the first sign of a change and the read, so that one read
/// gets the files that come together.
const SETTLE_TIME: Duration = Duration::from_millis(150);
/// The journal is also read this often with no sign of a change.
const UNSEEN_CHANGE_INTERVAL: Duration = Duration::from_secs(60);
/// A volume that the discovery misses keeps its entries (state Offline) for
/// this many passes (about 1 minute). Then its entries go.
const VOLUME_MISSING_PASSES: u32 = 4;
/// A failed journal read is tried again after 1 s, then 2 s, ... up to this.
const BACKOFF_START: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);
/// `file-index-updated` is sent at most this often while changes arrive.
const EMIT_GAP: Duration = Duration::from_secs(2);

pub fn catalog_debug_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("PRISM_CATALOG_DEBUG")
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

// ---------------------------------------------------------------------------
// Volume threads
// ---------------------------------------------------------------------------

/// What a volume thread shares with the status code.
struct RunShared {
    /// A `VolumeState` as a number.
    state: AtomicU8,
    /// Entries a running walk has found.
    progress: AtomicU64,
}

impl RunShared {
    fn new() -> Self {
        Self {
            state: AtomicU8::new(Self::code(VolumeState::Indexing)),
            progress: AtomicU64::new(0),
        }
    }

    fn code(state: VolumeState) -> u8 {
        match state {
            VolumeState::Ready => 0,
            VolumeState::Indexing => 1,
            VolumeState::Offline => 2,
            VolumeState::Error => 3,
        }
    }

    fn set_state(&self, state: VolumeState) {
        self.state.store(Self::code(state), Ordering::Relaxed);
    }

    fn state(&self) -> VolumeState {
        match self.state.load(Ordering::Relaxed) {
            0 => VolumeState::Ready,
            1 => VolumeState::Indexing,
            2 => VolumeState::Offline,
            _ => VolumeState::Error,
        }
    }
}

/// One volume as its thread sees it.
struct VolumeCtl {
    volume_id: String,
    mount: PathBuf,
    /// The mount path with a trailing backslash (`C:\`): the name in the
    /// coverage list and in the snapshot.
    mount_text: String,
    ntfs: bool,
    /// Set to stop the thread (volume removed, rebuild, exit).
    stop: AtomicBool,
    /// Set together with `stop`: it ends a sleep.
    wake: StopSignal,
    shared: RunShared,
}

impl VolumeCtl {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Stops the thread of the volume, also when it sleeps.
    fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake.set();
    }

    /// Sleeps for `total`. Returns false when stopped: `request_stop` wakes it.
    fn sleep(&self, total: Duration) -> bool {
        self.wake.sleep(total);
        !self.stopped()
    }
}

struct Run {
    ctl: Arc<VolumeCtl>,
    thread: Option<JoinHandle<()>>,
    started: Instant,
    /// Discovery passes in a row that did not find the volume. 0: the volume
    /// is mounted and its thread runs. More: its thread is stopped and its
    /// entries stay (state Offline) until `VOLUME_MISSING_PASSES`.
    missing: u32,
}

/// A run that reconcile takes out of the map or stops.
struct Leaving {
    ctl: Arc<VolumeCtl>,
    thread: Option<JoinHandle<()>>,
    /// The entries of the volume go. When false the volume stays in the
    /// store (it is Offline, or it starts again).
    remove_entries: bool,
    /// The run stays in the map as Offline.
    offline: bool,
}

/// Counts a running build for the `indexing` flag.
struct BuildGuard<'a> {
    builds: &'a AtomicUsize,
}

impl<'a> BuildGuard<'a> {
    fn new(builds: &'a AtomicUsize, ctl: &VolumeCtl) -> Self {
        builds.fetch_add(1, Ordering::SeqCst);
        ctl.shared.set_state(VolumeState::Indexing);
        Self { builds }
    }
}

impl Drop for BuildGuard<'_> {
    fn drop(&mut self) {
        self.builds.fetch_sub(1, Ordering::SeqCst);
    }
}

/// How the journal read loop ended.
enum LoopEnd {
    Stopped,
    /// The journal lost its history: walk the volume again.
    Rebuild,
}

struct Core {
    store: RwLock<Arc<FileStore>>,
    search_generation: AtomicU64,
    app_data_dir: RwLock<PathBuf>,
    exclusions: RwLock<Arc<Exclusions>>,
    runs: Mutex<HashMap<String, Run>>,
    /// Held while volume threads start or stop.
    reconcile: Mutex<()>,
    /// The snapshot is loaded (or known to be missing).
    loaded: AtomicBool,
    /// `warm` has not found the volumes yet.
    warming: AtomicBool,
    /// Builds that run now.
    builds: AtomicUsize,
    ready: AtomicBool,
    /// A journal checkpoint moved since the last save, with no entry change.
    cursor_moved: AtomicBool,
    save_lock: Mutex<()>,
    /// When the last save ended, well or not.
    last_save: Mutex<Instant>,
    /// Saves that failed since the last good one.
    failed_saves: AtomicU32,
}

#[derive(Clone)]
pub struct FileIndex {
    core: Arc<Core>,
}

impl Default for FileIndex {
    fn default() -> Self {
        Self {
            core: Arc::new(Core {
                store: RwLock::new(Arc::new(FileStore::new())),
                search_generation: AtomicU64::new(0),
                app_data_dir: RwLock::new(PathBuf::from(".")),
                exclusions: RwLock::default(),
                runs: Mutex::new(HashMap::new()),
                reconcile: Mutex::new(()),
                loaded: AtomicBool::new(false),
                warming: AtomicBool::new(false),
                builds: AtomicUsize::new(0),
                ready: AtomicBool::new(false),
                cursor_moved: AtomicBool::new(false),
                save_lock: Mutex::new(()),
                last_save: Mutex::new(Instant::now()),
                failed_saves: AtomicU32::new(0),
            }),
        }
    }
}

impl FileIndex {
    /// Loads the snapshot and the exclusion list of `app_data_dir`. A missing
    /// or bad snapshot gives an empty store (the volumes are built by walks).
    /// Returns the loaded snapshot file path when a snapshot was mapped.
    pub fn init(&self, app_data_dir: &Path) -> Option<PathBuf> {
        *self.core.app_data_dir.write().unwrap_or_else(|e| e.into_inner()) = app_data_dir.to_path_buf();
        let (store, loaded_path) = match FileStore::load_fast_in(app_data_dir) {
            Ok((store, path)) => (store, Some(path)),
            Err(error) => {
                if has_snapshot_in(app_data_dir) {
                    eprintln!("[Prism Catalog] the snapshot is not usable, building again: {error}");
                } else {
                    eprintln!("[Prism Catalog] no snapshot yet, building the index");
                }
                (FileStore::new(), None)
            }
        };
        self.load_exclusions();
        if self.total_indexed(&store) > 0 {
            self.core.ready.store(true, Ordering::SeqCst);
        }
        *self.core.store.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(store);
        self.core.loaded.store(true, Ordering::SeqCst);
        loaded_path
    }

    fn load_exclusions(&self) {
        let dir = self.core.app_data_dir.read().unwrap_or_else(|e| e.into_inner()).clone();
        *self.core.exclusions.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(exclusions::load(&dir));
    }

    /// The store, for checks and probes (`examples/index_probe.rs`).
    #[doc(hidden)]
    pub fn store_handle(&self) -> Arc<FileStore> {
        self.store()
    }

    fn store(&self) -> Arc<FileStore> {
        self.core.store.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn exclusions(&self) -> Arc<Exclusions> {
        self.core.exclusions.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn app_data_dir(&self) -> PathBuf {
        self.core.app_data_dir.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn total_indexed(&self, store: &FileStore) -> u64 {
        store
            .volumes()
            .iter()
            .filter_map(|meta| store.volume_slot(&meta.volume_id))
            .map(|slot| store.live_count(slot))
            .sum()
    }

    pub fn begin_search(&self) -> u64 {
        self.core.search_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn indexing(&self) -> bool {
        self.core.warming.load(Ordering::Relaxed) || self.core.builds.load(Ordering::Relaxed) > 0
    }

    /// The coverage of each volume and the number of entries of the store.
    fn status(&self, store: &FileStore) -> (Vec<VolumeCoverage>, u64) {
        let mut volumes: Vec<VolumeCoverage> = self
            .core
            .runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|run| {
                let ctl = &run.ctl;
                let stored = store
                    .volume_slot(&ctl.volume_id)
                    .map_or(0, |slot| store.live_count(slot));
                let state = ctl.shared.state();
                let indexed_count = if state == VolumeState::Ready {
                    stored
                } else {
                    stored.max(ctl.shared.progress.load(Ordering::Relaxed))
                };
                VolumeCoverage {
                    drive: ctl.mount_text.clone(),
                    state,
                    indexed_count,
                    total_progress: None,
                }
            })
            .collect();
        volumes.sort_by(|a, b| a.drive.cmp(&b.drive));
        (volumes, self.total_indexed(store))
    }

    pub fn search_with_generation(
        &self,
        query: &str,
        limit: Option<usize>,
        generation: u64,
    ) -> FileSearchResponse {
        let store = self.store();
        let (volumes, total_indexed) = self.status(&store);
        let indexing = self.indexing();
        let ready = self.core.ready.load(Ordering::Relaxed) || total_indexed > 0;
        search::search_with_generation(
            query,
            limit,
            &store,
            &self.core.search_generation,
            generation,
            &volumes,
            total_indexed,
            indexing,
            ready,
        )
    }

    /// Reads coverage without taking the generation of an active search.
    pub fn status_response(&self) -> FileSearchResponse {
        let (volumes, total_indexed) = self.status(&self.store());
        FileSearchResponse {
            items: Vec::new(),
            ready: self.core.ready.load(Ordering::Relaxed) || total_indexed > 0,
            indexing: self.indexing(),
            path_browse: false,
            volumes,
            total_indexed,
            error: None,
        }
    }

    /// Builds every volume again from a walk (the UI's "rebuild index"
    /// action). The old entries stay searchable until the new ones are ready.
    pub fn rebuild(&self) {
        let this = self.clone();
        crate::runtime::spawn(async move {
            let _ = crate::runtime::spawn_blocking(move || {
                this.load_exclusions();
                let volumes = volume::discover_volumes();
                this.reconcile_volumes(volumes, true);
            })
            .await;
        });
    }

    /// `rebuild` after the index file was found damaged. The next start must not
    /// use that file, also when this run ends before the walks do: a bad sector
    /// that is read through the map ends the process.
    fn rebuild_damaged(&self) {
        store::forget_snapshot_in(&self.app_data_dir());
        self.rebuild();
    }

    /// Saves the snapshot when something changed. Call it before the process
    /// exits, off the UI thread. It stops the volume threads first, so the
    /// checkpoints stay as they are.
    pub fn flush_for_exit(&self) {
        for run in self.core.runs.lock().unwrap_or_else(|e| e.into_inner()).values() {
            run.ctl.request_stop();
        }
        self.save_snapshot("exit", true);
    }

    /// Tells the UI that the index changed. `content`: entries that a
    /// search can return changed, so the shown results and previews are
    /// refreshed. Without it only the status (ready, indexing, coverage) may
    /// have changed.
    fn emit_updated(&self, content: bool) {
        crate::host::emit(crate::host::CoreEvent::FileIndexUpdated { content });
    }

    // -----------------------------------------------------------------------
    // Snapshot
    // -----------------------------------------------------------------------

    /// Saves the store. With `only_if_changed` it does nothing when
    /// neither an entry nor a checkpoint changed since the last save. Call it
    /// on a thread that may block.
    fn save_snapshot(&self, why: &str, only_if_changed: bool) {
        // A store that was never loaded would replace a good file.
        if !self.core.loaded.load(Ordering::SeqCst) {
            return;
        }
        let _guard = self.core.save_lock.lock().unwrap_or_else(|e| e.into_inner());
        let store = self.store();
        if store.volumes().is_empty() {
            return;
        }
        if only_if_changed && !store.is_dirty() && !self.core.cursor_moved.load(Ordering::SeqCst) {
            return;
        }
        self.core.cursor_moved.store(false, Ordering::SeqCst);
        let dir = self.app_data_dir();
        let started = Instant::now();
        let result = store.save_in(&dir);
        *self.core.last_save.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        match result {
            Ok(saved) => {
                self.core.failed_saves.store(0, Ordering::SeqCst);
                let what = if saved.full { "snapshot" } else { "changes" };
                eprintln!(
                    "[Prism Catalog] {what} saved ({why}): {} KB in {} ms",
                    saved.bytes.div_ceil(1024),
                    started.elapsed().as_millis()
                );
            }
            Err(error) => {
                self.core.cursor_moved.store(true, Ordering::SeqCst);
                self.core.failed_saves.fetch_add(1, Ordering::SeqCst);
                eprintln!("[Prism Catalog] cannot save the snapshot ({why}): {error}");
            }
        }
    }

    /// Something is not in the file, and the last save is old enough for it
    /// (`save_interval`). A file with an old cursor makes the next start read
    /// a long journal, or walk the volume.
    fn snapshot_due(&self) -> bool {
        let store = self.store();
        let dirty = store.is_dirty();
        if !dirty && !self.core.cursor_moved.load(Ordering::SeqCst) {
            return false;
        }
        let since_save = self.core.last_save.lock().unwrap_or_else(|e| e.into_inner()).elapsed();
        let failures = self.core.failed_saves.load(Ordering::SeqCst);
        since_save >= save_interval(dirty, store.owned_base_bytes(), failures)
    }

    // -----------------------------------------------------------------------
    // Volumes
    // -----------------------------------------------------------------------

    /// Starts a thread for each new volume and stops the thread of each
    /// volume that is gone (its entries stay for a short time, then go).
    /// With `force` every thread restarts and builds its volume from a new
    /// walk.
    fn reconcile_volumes(&self, discovered: Vec<VolumeInfo>, force: bool) {
        let _reconcile = self.core.reconcile.lock().unwrap_or_else(|e| e.into_inner());

        // The wanted volumes: accessible, one for each id and each mount.
        let mut wanted: Vec<(VolumeInfo, PathBuf)> = Vec::new();
        for info in discovered.into_iter().filter(|info| info.accessible) {
            let Some(mount) = info.canonical_mount_path() else { continue };
            let key = mount.to_string_lossy().to_lowercase();
            let taken = wanted.iter().any(|(held, held_mount)| {
                held.volume_id == info.volume_id || held_mount.to_string_lossy().to_lowercase() == key
            });
            if !taken {
                wanted.push((info, mount));
            }
        }

        // Phase 1: take out the threads that must stop. A volume that the
        // discovery does not find stays in the map as Offline with its
        // entries, until it is missing for `VOLUME_MISSING_PASSES` passes in
        // a row.
        let mut leaving: Vec<Leaving> = Vec::new();
        {
            let mut runs = self.core.runs.lock().unwrap_or_else(|e| e.into_inner());
            let ids: Vec<String> = runs.keys().cloned().collect();
            for id in ids {
                let kept = wanted.iter().find(|(info, _)| info.volume_id == id);
                let Some(run) = runs.get_mut(&id) else { continue };
                let Some((_, mount)) = kept else {
                    run.missing += 1;
                    if run.missing >= VOLUME_MISSING_PASSES {
                        if let Some(run) = runs.remove(&id) {
                            leaving.push(Leaving {
                                ctl: run.ctl,
                                thread: run.thread,
                                remove_entries: true,
                                offline: false,
                            });
                        }
                    } else if run.missing == 1 {
                        leaving.push(Leaving {
                            ctl: Arc::clone(&run.ctl),
                            thread: run.thread.take(),
                            remove_entries: false,
                            offline: true,
                        });
                    }
                    continue;
                };
                let same_mount = mount_text(mount).eq_ignore_ascii_case(&run.ctl.mount_text);
                // A thread that ended by itself failed. It does not get a new
                // walk of the volume every few seconds.
                let finished = run.thread.as_ref().is_none_or(JoinHandle::is_finished)
                    && run.started.elapsed() >= WALK_RETRY_INTERVAL;
                // An Offline volume that is back starts again like a new one:
                // the journal decides between a catch-up and a walk.
                if force || !same_mount || finished || run.missing > 0 {
                    if let Some(run) = runs.remove(&id) {
                        leaving.push(Leaving {
                            ctl: run.ctl,
                            thread: run.thread,
                            remove_entries: false,
                            offline: false,
                        });
                    }
                }
            }
        }

        // Phase 2: stop them and wait. The store changes only after the
        // thread is gone: a late write could reach a slot that another
        // volume took.
        let store = self.store();
        for leave in &leaving {
            leave.ctl.request_stop();
        }
        for mut leave in leaving {
            if let Some(thread) = leave.thread.take() {
                let _ = thread.join();
            }
            if leave.offline {
                eprintln!("[Prism Catalog] volume {} is offline", leave.ctl.mount_text);
                leave.ctl.shared.set_state(VolumeState::Offline);
            }
            if leave.remove_entries {
                eprintln!("[Prism Catalog] volume {} is gone", leave.ctl.mount_text);
                store.remove_volume(&leave.ctl.volume_id);
            }
        }
        // Entries of volumes that this run does not know (a snapshot of
        // a drive that is not mounted now). An Offline volume keeps them.
        if !wanted.is_empty() {
            let runs = self.core.runs.lock().unwrap_or_else(|e| e.into_inner());
            for meta in store.volumes() {
                if !wanted.iter().any(|(info, _)| info.volume_id == meta.volume_id)
                    && !runs.contains_key(&meta.volume_id)
                {
                    store.remove_volume(&meta.volume_id);
                }
            }
        }

        // Phase 3: start the new threads. The lock stays held, so a fast
        // thread that checks "every volume built" sees all of them.
        let mut runs = self.core.runs.lock().unwrap_or_else(|e| e.into_inner());
        for (info, mount) in wanted {
            if runs.contains_key(&info.volume_id) {
                continue;
            }
            let ctl = Arc::new(VolumeCtl {
                volume_id: info.volume_id.clone(),
                mount_text: mount_text(&mount),
                mount,
                ntfs: info.fs_type.eq_ignore_ascii_case("NTFS"),
                stop: AtomicBool::new(false),
                wake: StopSignal::default(),
                shared: RunShared::new(),
            });
            let index = self.clone();
            let thread_ctl = Arc::clone(&ctl);
            let spawned = std::thread::Builder::new()
                .name(format!("catalog-{}", ctl.mount_text))
                .spawn(move || index.volume_main(&thread_ctl, force));
            match spawned {
                Ok(thread) => {
                    runs.insert(info.volume_id, Run { ctl, thread: Some(thread), started: Instant::now(), missing: 0 });
                }
                Err(error) => eprintln!("[Prism Catalog] cannot start the thread of {}: {error}", ctl.mount_text),
            }
        }
    }

    /// The body of a volume thread.
    fn volume_main(&self, ctl: &VolumeCtl, force: bool) {
        let journal = if ctl.ntfs {
            JournalVolume::open(&ctl.mount)
                .ok()
                .filter(|journal| journal.query().is_ok())
        } else {
            None
        };
        match journal {
            Some(journal) => self.journal_loop(ctl, &journal, force),
            None => self.walk_loop(ctl, force),
        }
    }

    /// The first build of a volume ended (well or not): publishes results
    /// immediately and schedules snapshot persistence asynchronously so disk
    /// I/O never delays search readiness or coalesced multi-volume saves.
    fn finish_build(&self, ctl: &VolumeCtl, state: VolumeState, rebuilt: bool) {
        ctl.shared.set_state(state);
        self.core.ready.store(true, Ordering::SeqCst);
        self.emit_updated(rebuilt && state == VolumeState::Ready);
        if rebuilt && state == VolumeState::Ready {
            let index = self.clone();
            crate::runtime::spawn_blocking(move || {
                index.save_snapshot("build", true);
            });
        }
    }

    /// Walks `ctl.mount` directly into the store with `meta` over one bounded
    /// batch channel. A first build uses more threads and no EcoQoS so the user
    /// gets searchable results quickly. The old entries stay when the walk fails,
    /// and when a volume with no journal still has the same names.
    fn walk_into_store(
        &self,
        ctl: &VolumeCtl,
        meta: VolumeMeta,
        synthetic: bool,
        fast_build: bool,
    ) -> Result<Walked, String> {
        let store = self.store();
        let exclusions = self.exclusions();
        ctl.shared.progress.store(0, Ordering::Relaxed);
        let options = WalkOptions {
            threads: if fast_build { walk::first_build_threads() } else { walk::WALK_THREADS },
            background_throttle: !fast_build,
            synthetic,
        };
        // A volume with no journal has no use for the journal id: it holds the
        // digest of the names that the last walk found.
        let digest = AtomicU64::new(0);
        let last_digest = store
            .volumes()
            .into_iter()
            .find(|held| synthetic && VolumeMeta { journal_id: 0, ..held.clone() } == meta)
            .map(|held| held.journal_id);
        let build_started = Instant::now();
        let mut walked = Err("the walk thread failed".to_string());
        let slot = std::thread::scope(|scope| {
            let (sender, receiver) = sync_channel::<Vec<FsNode>>(32);
            let (matcher, stop, progress, digest) =
                (&*exclusions, &ctl.stop, &ctl.shared.progress, &digest);
            let root = ctl.mount.as_path();
            let walker = scope.spawn(move || {
                walk::walk_volume_to_sender(root, matcher, stop, options, sender, Some(progress), digest)
            });
            // The nodes end before the walk says whether it failed. The new
            // entries go live only after that.
            store.replace_volume_batched_checked(meta, receiver, || {
                if let Ok(result) = walker.join() {
                    walked = result;
                }
                walked.is_ok() && last_digest != Some(digest.load(Ordering::SeqCst))
            })
        });
        match (slot, walked) {
            (Some(slot), Ok(stats)) => {
                if synthetic {
                    store.set_checkpoint(slot, digest.load(Ordering::SeqCst), 0);
                }
                eprintln!(
                    "[Prism Catalog] walked {}: {} entries, {} folders, {} not read, walk {} ms, total {} ms ({} threads)",
                    ctl.mount_text,
                    stats.entries,
                    stats.folders,
                    stats.denied,
                    stats.ms,
                    build_started.elapsed().as_millis(),
                    options.threads,
                );
                Ok(Walked::Replaced(slot))
            }
            (_, Err(_)) if ctl.stopped() => Ok(Walked::Stopped),
            (_, Err(error)) => Err(error),
            (None, Ok(_)) => Ok(Walked::Same),
        }
    }

    fn volume_meta(&self, ctl: &VolumeCtl, backend: VolumeBackend, root_record: u64) -> VolumeMeta {
        VolumeMeta {
            volume_id: ctl.volume_id.clone(),
            mount_path: ctl.mount_text.clone(),
            root_record,
            backend,
            journal_id: 0,
            next_usn: 0,
            exclusions: self.exclusions().fingerprint(),
        }
    }

    // -----------------------------------------------------------------------
    // Walk volumes
    // -----------------------------------------------------------------------

    /// The next walk that ends well replaces the entries of the volume, also
    /// when it finds the same names: a rebuild has to repair damaged ones.
    fn forget_last_walk(&self, ctl: &VolumeCtl) {
        let store = self.store();
        if let Some(slot) = store.volume_slot(&ctl.volume_id) {
            store.set_checkpoint(slot, 0, 0);
        }
    }

    /// A volume with no journal: walk now, and again after `walk_pause`.
    fn walk_loop(&self, ctl: &VolumeCtl, force: bool) {
        if force {
            self.forget_last_walk(ctl);
        }
        let mut failures = 0;
        loop {
            let started = Instant::now();
            let result = {
                let _build = BuildGuard::new(&self.core.builds, ctl);
                let meta = self.volume_meta(ctl, VolumeBackend::Walk, 0);
                let fast = self.store().volume_slot(&ctl.volume_id).is_none();
                self.walk_into_store(ctl, meta, true, fast)
            };
            match result {
                Ok(Walked::Stopped) => return,
                Ok(Walked::Same) => self.finish_build(ctl, VolumeState::Ready, false),
                Ok(Walked::Replaced(_)) => self.finish_build(ctl, VolumeState::Ready, true),
                Err(ref error) => {
                    eprintln!("[Prism Catalog] walk of {} failed: {error}", ctl.mount_text);
                    self.finish_build(ctl, VolumeState::Error, true);
                }
            }
            failures = if result.is_err() { failures + 1 } else { 0 };
            if !ctl.sleep(walk_pause(started.elapsed(), failures)) {
                return;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Journal volumes
    // -----------------------------------------------------------------------

    /// A volume with a journal: build or catch up, then read the journal.
    fn journal_loop(&self, ctl: &VolumeCtl, journal: &JournalVolume, force: bool) {
        let mut force = force;
        let mut backoff = BACKOFF_START;
        loop {
            if ctl.stopped() {
                return;
            }
            let started = match self.journal_start(ctl, journal, force) {
                Ok(Some(started)) => started,
                Ok(None) => return,
                Err(JournalError::NotActive(message)) => {
                    // The journal was deleted: this volume can only be walked.
                    eprintln!("[Prism Catalog] {}: {message}", ctl.mount_text);
                    self.walk_loop(ctl, force);
                    return;
                }
                Err(error) => {
                    eprintln!("[Prism Catalog] cannot start {}: {error}", ctl.mount_text);
                    self.finish_build(ctl, VolumeState::Error, false);
                    if !ctl.sleep(backoff) {
                        return;
                    }
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                    continue;
                }
            };
            backoff = BACKOFF_START;
            self.finish_build(ctl, VolumeState::Ready, started.rebuilt);
            match self.read_loop(ctl, journal, &started) {
                LoopEnd::Stopped => return,
                // The history is lost: the next start walks the volume.
                LoopEnd::Rebuild => force = true,
            }
        }
    }

    /// Chooses where the journal reader starts. A saved checkpoint that the
    /// journal still holds is used. Any other case walks the volume: the USN
    /// is recorded BEFORE the walk, so the reader replays what changed
    /// during the walk.
    fn journal_start(
        &self,
        ctl: &VolumeCtl,
        journal: &JournalVolume,
        force: bool,
    ) -> Result<Option<JournalStart>, JournalError> {
        let query = journal.query()?;
        let store = self.store();
        let exclusions = self.exclusions();
        let stored = if force {
            None
        } else {
            store.volumes().into_iter().find(|meta| {
                meta.volume_id == ctl.volume_id
                    && meta.backend == VolumeBackend::Journal
                    && meta.mount_path.eq_ignore_ascii_case(&ctl.mount_text)
            })
        };
        let checkpoint = stored
            .as_ref()
            .map(|meta| JournalCheckpoint { journal_id: meta.journal_id, next_usn: meta.next_usn });
        match journal_continuity(checkpoint, query) {
            JournalContinuity::Current | JournalContinuity::CatchUp => {
                let (Some(meta), Some(slot)) = (stored, store.volume_slot(&ctl.volume_id)) else {
                    return Err(JournalError::Failed("the saved volume is missing".to_string()));
                };
                let new_list = meta.exclusions != exclusions.fingerprint();
                if new_list && !self.adopt_exclusions(ctl, &store, slot, &exclusions) {
                    return Ok(None);
                }
                Ok(Some(JournalStart {
                    slot,
                    journal_id: meta.journal_id,
                    usn: meta.next_usn,
                    rebuilt: new_list,
                }))
            }
            JournalContinuity::Rebuild(reason) => {
                eprintln!("[Prism Catalog] walking {} ({reason:?})", ctl.mount_text);
                let _build = BuildGuard::new(&self.core.builds, ctl);
                let root = walk::root_record(&ctl.mount).map_err(JournalError::Failed)?;
                let mut meta = self.volume_meta(ctl, VolumeBackend::Journal, root);
                meta.journal_id = query.journal_id;
                meta.next_usn = query.next_usn;
                let fast = force || store.volume_slot(&ctl.volume_id).is_none();
                let walked = self.walk_into_store(ctl, meta, false, fast).map_err(JournalError::Failed)?;
                let Walked::Replaced(slot) = walked else { return Ok(None) };
                Ok(Some(JournalStart {
                    slot,
                    journal_id: query.journal_id,
                    usn: query.next_usn,
                    rebuilt: true,
                }))
            }
        }
    }

    /// Reads the journal and applies it, until the thread stops or the
    /// journal loses its history. The cursor is local. The store gets it with
    /// each batch that changes an entry, and at most every
    /// `CURSOR_PUBLISH_GAP` otherwise (and when the loop stops).
    fn read_loop(&self, ctl: &VolumeCtl, journal: &JournalVolume, start: &JournalStart) -> LoopEnd {
        let store = self.store();
        let exclusions = self.exclusions();
        let (slot, journal_id) = (start.slot, start.journal_id);
        let disk = VolumeDisk { journal, reader: RefCell::default(), cancel: &ctl.stop };
        let mut pace = Pace { watch: NameWatch::open(&ctl.mount), signaled: false };
        let mut cursor = start.usn;
        let mut published = cursor;
        let mut last_publish = Instant::now();
        let mut buffer: Vec<u8> = Vec::new();
        let mut backoff = BACKOFF_START;
        let mut unannounced = false;
        let mut last_emit = Instant::now();
        loop {
            if ctl.stopped() {
                if cursor != published {
                    self.publish_cursor(&store, slot, journal_id, cursor);
                }
                return LoopEnd::Stopped;
            }
            let read_at = Instant::now();
            match journal.read_with(&mut buffer, cursor, journal_id) {
                Ok(batch) => {
                    backoff = BACKOFF_START;
                    // `None`: a walk was stopped. The next run reads the batch again.
                    let index = (&*store, slot);
                    let Some(changes) = feed::changes_of(&batch.records, &index, &disk, &exclusions) else {
                        continue;
                    };
                    cursor = batch.next_usn;
                    // Most records of a build are about excluded folders. They
                    // change no entry, and the UI keeps its results.
                    if !changes.is_empty() {
                        unannounced |= store.apply_and_checkpoint(slot, &changes, journal_id, cursor);
                        self.core.cursor_moved.store(true, Ordering::SeqCst);
                    } else if cursor != published && last_publish.elapsed() >= CURSOR_PUBLISH_GAP {
                        self.publish_cursor(&store, slot, journal_id, cursor);
                    }
                    if !changes.is_empty() || last_publish.elapsed() >= CURSOR_PUBLISH_GAP {
                        published = cursor;
                        last_publish = Instant::now();
                    }
                    if unannounced && last_emit.elapsed() >= EMIT_GAP {
                        unannounced = false;
                        last_emit = Instant::now();
                        self.emit_updated(true);
                    }
                    if !batch.more {
                        let limit = if unannounced { EMIT_GAP } else { UNSEEN_CHANGE_INTERVAL };
                        pace.rest(ctl, read_at, batch.records.is_empty(), limit);
                    }
                }
                Err(JournalError::HistoryLost(message) | JournalError::NotActive(message)) => {
                    eprintln!("[Prism Catalog] {}: {message}", ctl.mount_text);
                    return LoopEnd::Rebuild;
                }
                Err(JournalError::Failed(message)) => {
                    eprintln!("[Prism Catalog] journal read of {} failed: {message}", ctl.mount_text);
                    if !ctl.sleep(backoff) {
                        return LoopEnd::Stopped;
                    }
                    backoff = (backoff * 2).min(BACKOFF_MAX);
                }
            }
        }
    }

    /// Gives the cursor to the store. The next save keeps it, with or
    /// without an entry change.
    fn publish_cursor(&self, store: &FileStore, slot: VolumeSlot, journal_id: u64, cursor: i64) {
        store.advance_checkpoint(slot, journal_id, cursor);
        self.core.cursor_moved.store(true, Ordering::SeqCst);
    }

    /// Brings the entries of a volume in line with a changed exclusion list, with
    /// no new walk of the volume: what a rule takes now goes out of the index,
    /// and only the folders that no rule takes any more are walked. False when
    /// the thread was stopped: the next start does it again.
    fn adopt_exclusions(&self, ctl: &VolumeCtl, store: &FileStore, slot: VolumeSlot, rules: &Exclusions) -> bool {
        let started = Instant::now();
        let ListChange { hide, tagged, show } = store.compare_exclusions(slot, rules);
        let has_tag = |path: &str| exclusions::is_cache_tag(&Path::new(path).join(exclusions::CACHE_TAG_FILE));
        let mut changes: Vec<FsChange> = hide.into_iter().map(FsChange::Upsert).collect();
        changes.extend(
            tagged.into_iter().filter(|folder| has_tag(&folder.path)).map(|folder| FsChange::Upsert(folder.node)),
        );
        let hidden = changes.len();
        let mut reader = FolderReader::default();
        let mut nodes = Vec::new();
        for FolderAt { node, path } in show {
            let Ok(metadata) = std::fs::symlink_metadata(&path) else { continue };
            if metadata.is_symlink() {
                nodes.push(node);
            } else if !reader.walk(&path, &node, rules, &ctl.stop, &mut nodes) {
                return false;
            }
        }
        let shown = nodes.len();
        changes.extend(nodes.into_iter().map(FsChange::Upsert));
        let before = store.live_count(slot);
        store.apply(slot, &changes);
        store.finish_exclusions(slot, rules.fingerprint());
        eprintln!(
            "[Prism Catalog] new exclusion list for {}: {hidden} folders out, {shown} entries in, \
             {before} -> {} entries in {} ms",
            ctl.mount_text,
            store.live_count(slot),
            started.elapsed().as_millis(),
        );
        true
    }
}

/// When the journal reader reads again.
struct Pace {
    /// `None`: the volume cannot say when a name changes. It is read each second.
    watch: Option<NameWatch>,
    /// The last rest ended because a name changed.
    signaled: bool,
}

impl Pace {
    /// Rests until the journal can have something new, for `limit` at most. A
    /// change shows within about a second, and while many names change there is
    /// one read each second.
    fn rest(&mut self, ctl: &VolumeCtl, read_at: Instant, was_empty: bool, limit: Duration) {
        // A name changed, and the journal had no record of it yet: look again.
        let too_early = was_empty && std::mem::take(&mut self.signaled);
        let Some(watch) = self.watch.as_ref().filter(|_| !too_early) else {
            ctl.sleep(READ_GAP);
            return;
        };
        match watch.wait(&ctl.wake, limit) {
            Wake::Changed => {
                self.signaled = true;
                ctl.sleep(READ_GAP.saturating_sub(read_at.elapsed()).max(SETTLE_TIME));
            }
            Wake::Quiet => self.signaled = false,
            Wake::Broken => self.watch = None,
        }
    }
}

/// How a walk of a whole volume ended.
enum Walked {
    Stopped,
    /// The volume still has the names that the store has.
    Same,
    Replaced(VolumeSlot),
}

/// How long a volume with no journal rests after a walk that took `took`.
/// `failures`: how many walks in a row failed.
fn walk_pause(took: Duration, failures: u32) -> Duration {
    let least = match failures {
        0 => WALK_VOLUME_INTERVAL,
        _ => WALK_RETRY_INTERVAL * 2u32.pow((failures - 1).min(8)),
    };
    least.max(took * WALK_REST_FACTOR).min(WALK_INTERVAL_MAX)
}

/// How old the last save has to be before the next one.
fn save_interval(dirty: bool, owned_base: usize, failures: u32) -> Duration {
    let interval = if dirty && owned_base >= OWNED_BASE_BYTES {
        OWNED_BASE_SAVE_INTERVAL
    } else if dirty {
        SAVE_INTERVAL
    } else {
        QUIET_SAVE_INTERVAL
    };
    (interval * 2u32.pow(failures.min(8))).min(FAILED_SAVE_INTERVAL_MAX)
}

/// Where a journal reader starts.
struct JournalStart {
    slot: VolumeSlot,
    journal_id: u64,
    usn: i64,
    /// The volume was walked now, or a new exclusion list changed its entries
    /// (the snapshot has to be saved).
    rebuilt: bool,
}

/// The mount path with a trailing backslash.
fn mount_text(mount: &Path) -> String {
    let text = mount.to_string_lossy();
    format!("{}\\", text.trim_end_matches(['\\', '/']))
}

/// Starts the file index in the background: loads the snapshot, then builds
/// or updates every volume and keeps them current. Never on the startup path.
pub fn warm(index: FileIndex, app_data_dir: PathBuf) {
    index.core.warming.store(true, Ordering::SeqCst);
    crate::runtime::spawn(async move {
        let init_index = index.clone();
        let init_dir = app_data_dir.clone();
        let loaded_path = crate::runtime::spawn_blocking(move || init_index.init(&init_dir))
            .await
            .ok()
            .flatten();

        // Scrub the exact fast-loaded snapshot file asynchronously in the
        // background using a temporary mapping that unmaps on return so startup
        // working set stays tiny.
        if let Some(snap_path) = loaded_path {
            let verify_index = index.clone();
            crate::runtime::spawn(async move {
                let res = crate::runtime::spawn_blocking(move || {
                    FileStore::verify_snapshot(&snap_path)
                })
                .await;
                if let Ok(Err(error)) = res {
                    eprintln!(
                        "[Prism Catalog] background snapshot verification failed, rebuilding: {error}"
                    );
                    verify_index.rebuild_damaged();
                }
            });
        }

        let discovery = Arc::new(Mutex::new(Discovery::default()));
        loop {
            let (reconcile_index, discovery) = (index.clone(), Arc::clone(&discovery));
            let _ = crate::runtime::spawn_blocking(move || {
                let mut discovery = discovery.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(volumes) = discovery.look(VOLUME_MISSING_PASSES) {
                    reconcile_index.reconcile_volumes(volumes, false);
                }
            })
            .await;
            index.core.warming.store(false, Ordering::SeqCst);

            // A save or a merge met a damaged file.
            if index.store().take_damaged() {
                eprintln!("[Prism Catalog] the index file is damaged, building again");
                index.rebuild_damaged();
            }
            // A new snapshot takes about a second of one core. It waits until the
            // user is done with the palette.
            if index.snapshot_due() && !crate::palette_window::is_prism_foreground() {
                let save_index = index.clone();
                let _ = crate::runtime::spawn_blocking(move || save_index.save_snapshot("timer", false)).await;
            }
            crate::runtime::sleep(VOLUME_DISCOVERY_INTERVAL).await;
        }
    });
}

pub fn quick_access() -> Vec<QuickAccessEntry> {
    known_locations()
        .into_iter()
        .filter(|(_, path, _)| path.is_dir())
        .map(|(name, path, kind)| QuickAccessEntry {
            name: name.to_string(),
            path: path.to_string_lossy().into_owned(),
            kind: kind.to_string(),
        })
        .collect()
}

pub(super) fn known_locations() -> Vec<(&'static str, PathBuf, &'static str)> {
    [
        ("Home", &FOLDERID_Profile, "home"),
        ("Desktop", &FOLDERID_Desktop, "desktop"),
        ("Downloads", &FOLDERID_Downloads, "downloads"),
        ("Documents", &FOLDERID_Documents, "documents"),
        ("Pictures", &FOLDERID_Pictures, "pictures"),
        ("Music", &FOLDERID_Music, "music"),
        ("Videos", &FOLDERID_Videos, "videos"),
    ]
    .into_iter()
    .filter_map(|(name, id, kind)| crate::win32::known_folder(id).map(|path| (name, path, kind)))
    .collect()
}

const THUMBNAIL_MAX_BYTES: u64 = 32 * 1024 * 1024;
const THUMBNAIL_SIZE: u32 = 64;
/// The preview is only 64px, but some decoders (WebP, interlaced PNG) first
/// allocate a full bitmap sized by the header. Cap the declared dimensions so a
/// small decompression bomb (huge width/height in a tiny file) cannot force a
/// large allocation. Mirrors the custom-icon decoder.
const THUMBNAIL_MAX_EDGE: u32 = 8_192;
const THUMBNAIL_MAX_PIXELS: u64 = 16_777_216; // 8_192 * 2_048
/// Bounds the per-request decode work; callers split longer lists into
/// batches of this size.
pub const THUMBNAIL_BATCH_CAP: usize = 64;

fn thumbnail_dimensions_within_limit(width: u32, height: u32) -> bool {
    width != 0
        && height != 0
        && width.max(height) <= THUMBNAIL_MAX_EDGE
        && u64::from(width) * u64::from(height) <= THUMBNAIL_MAX_PIXELS
}

/// One version of a file, as its preview sees it. An edit in place changes
/// the size or the write time; a replacement also changes the creation time.
/// The journal reports neither data writes nor (with the same name) a
/// replacement, so a preview is checked against this instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    created: Option<std::time::SystemTime>,
}

impl FileStamp {
    fn of(metadata: &std::fs::Metadata) -> Self {
        Self { len: metadata.len(), modified: metadata.modified().ok(), created: metadata.created().ok() }
    }
}

/// The answer for one path of [`file_thumbnails`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Thumbnail {
    /// The file still has the stamp that the caller knows: no decode.
    Unchanged,
    /// The preview of the file as it is now. `stamp` is `None` when the file
    /// cannot be read; `image` is `None` when it has no preview.
    Read { stamp: Option<FileStamp>, image: Option<String> },
}

fn file_thumbnail(path: &str, known: Option<FileStamp>) -> Thumbnail {
    let path = Path::new(path);
    let metadata = if path.is_absolute() { std::fs::metadata(path).ok() } else { None };
    let Some(metadata) = metadata.filter(|metadata| !metadata.is_dir()) else {
        return Thumbnail::Read { stamp: None, image: None };
    };
    let stamp = FileStamp::of(&metadata);
    if known == Some(stamp) {
        return Thumbnail::Unchanged;
    }
    // The stamp is read before the decode: a write during the decode leaves
    // an older stamp, and the next check reads the file again.
    Thumbnail::Read { stamp: Some(stamp), image: image_thumbnail(path, metadata.len()) }
}

/// Previews for a batch of paths, returned in input order. Each path comes
/// with the stamp of the preview that the caller holds, if any: a file that
/// still has it is not decoded again. One IPC round trip per batch replaces
/// a per-file request storm.
pub fn file_thumbnails(requests: Vec<(String, Option<FileStamp>)>) -> Vec<Thumbnail> {
    requests
        .into_iter()
        .take(THUMBNAIL_BATCH_CAP)
        .map(|(path, known)| file_thumbnail(&path, known))
        .collect()
}

/// The lowercase extensions that get a file thumbnail.
const THUMBNAIL_EXTENSIONS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "bmp", "webp"];

fn image_thumbnail(path: &Path, len: u64) -> Option<String> {
    let extension = path.extension()?.to_string_lossy().to_lowercase();
    if !THUMBNAIL_EXTENSIONS.contains(&extension.as_str()) {
        return None;
    }
    if len > THUMBNAIL_MAX_BYTES {
        return None;
    }
    let preview = crate::pixels::thumbnail(path, THUMBNAIL_SIZE, thumbnail_dimensions_within_limit)?;
    Some(crate::shell_icon::png_data_url(&preview.to_png()?))
}

#[cfg(test)]
mod tests {
    use super::store::{SNAPSHOT_CURRENT_FILE, SNAPSHOT_FILE};
    use super::*;

    /// A fresh folder under the repo's `target/tmp` (the shell cannot write to `%TEMP%`).
    fn data_dir(label: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp")
            .join(format!("prism-index-test-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn node(record: u64, parent: u64, name: &str, is_dir: bool, excluded: bool) -> FsNode {
        FsNode { record, seq: 1, parent_record: parent, name: name.into(), is_dir, excluded, link: false }
    }

    // --- FileIndex ---

    fn start(dir: &Path) -> FileIndex {
        let index = FileIndex::default();
        index.init(dir);
        index
    }

    #[test]
    fn a_start_with_no_snapshot_has_an_empty_store_and_writes_the_exclusion_file() {
        let dir = data_dir("no-snapshot");
        let index = start(&dir);
        let (volumes, total) = index.status(&index.store());
        assert!(volumes.is_empty());
        assert_eq!(total, 0);
        assert!(!index.search_with_generation("plan", None, 0).ready);
        assert!(dir.join(exclusions::EXCLUSIONS_FILE).exists());
        // An empty store is never written over a snapshot.
        index.save_snapshot("test", false);
        assert!(!dir.join(SNAPSHOT_CURRENT_FILE).exists());
        assert!(!dir.join(SNAPSHOT_FILE).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stop_wakes_a_sleeping_volume_thread() {
        let ctl = Arc::new(VolumeCtl {
            volume_id: "v".into(),
            mount: PathBuf::from("X:\\"),
            mount_text: "X:\\".into(),
            ntfs: true,
            stop: AtomicBool::new(false),
            wake: StopSignal::default(),
            shared: RunShared::new(),
        });
        assert!(ctl.sleep(Duration::from_millis(20)), "a full sleep");
        let sleeper = Arc::clone(&ctl);
        let started = Instant::now();
        let thread = std::thread::spawn(move || assert!(!sleeper.sleep(Duration::from_secs(60))));
        ctl.request_stop();
        thread.join().expect("stopped");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_save_comes_soon_for_an_index_in_private_memory() {
        assert_eq!(save_interval(true, 0, 0), SAVE_INTERVAL);
        assert_eq!(save_interval(true, 12 << 20, 0), OWNED_BASE_SAVE_INTERVAL);
        assert_eq!(save_interval(false, 0, 0), QUIET_SAVE_INTERVAL);
    }

    #[test]
    fn saves_that_fail_come_less_and_less_often() {
        let minutes = |failures| save_interval(true, 12 << 20, failures).as_secs() / 60;
        assert_eq!([0, 1, 2, 3, 5, 6, 40, u32::MAX].map(minutes), [1, 2, 4, 8, 32, 60, 60, 60]);
        assert_eq!(save_interval(false, 0, 1), FAILED_SAVE_INTERVAL_MAX);
    }

    #[test]
    fn a_saved_snapshot_is_loaded_at_the_next_start() {
        let dir = data_dir("snapshot");
        let first = start(&dir);
        let meta = VolumeMeta {
            volume_id: "vol-test".into(),
            mount_path: r"C:\".into(),
            root_record: 5,
            backend: VolumeBackend::Journal,
            journal_id: 3,
            next_usn: 40,
            exclusions: first.exclusions().fingerprint(),
        };
        first.store().replace_volume(
            meta,
            vec![node(6, 5, "docs", true, false), node(7, 6, "plan.txt", false, false)],
        );
        first.save_snapshot("test", false);
        assert!(dir.join(SNAPSHOT_CURRENT_FILE).exists());
        drop(first);

        let second = start(&dir);
        let (_, total) = second.status(&second.store());
        assert_eq!(total, 2);
        let volumes = second.store().volumes();
        assert_eq!((volumes[0].journal_id, volumes[0].next_usn), (3, 40));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_new_list_changes_the_index_without_a_walk_of_the_volume() {
        // A volume whose root is a test folder: the paths are real ones.
        let dir = data_dir("adopt");
        let root = dir.canonicalize().unwrap();
        let root = PathBuf::from(root.to_string_lossy().trim_start_matches(r"\\?\"));
        const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55";
        for (name, text) in [
            (r"app\Cargo.toml", ""),
            (r"app\target\out.bin", ""),
            (r"tool\CACHEDIR.TAG", TAG),
            (r"tool\blob.bin", ""),
            (r"web\node_modules\pkg\index.js", ""),
            (r"plain\target\plan.txt", ""),
            (r"kept\CACHEDIR.TAG", TAG),
            (r"kept\.tox\log.txt", ""),
        ] {
            std::fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
            std::fs::write(root.join(name), text).unwrap();
        }
        let ctl = VolumeCtl {
            volume_id: "vol-adopt".into(),
            mount_text: mount_text(&root),
            mount: root.clone(),
            ntfs: true,
            stop: AtomicBool::new(false),
            wake: StopSignal::default(),
            shared: RunShared::new(),
        };
        let index = FileIndex::default();
        let use_list = |lines: &[&str]| {
            *index.core.exclusions.write().unwrap() = Arc::new(Exclusions::with_home(lines, None));
            index.exclusions()
        };
        let below_root = |store: &FileStore| {
            let prefix = ctl.mount_text.to_lowercase();
            let mut paths: Vec<String> =
                store.paths_below(&prefix).into_iter().map(|(path, _)| path[prefix.len()..].to_string()).collect();
            paths.sort();
            paths
        };

        use_list(&["node_modules", ".tox"]);
        let meta = index.volume_meta(&ctl, VolumeBackend::Journal, walk::root_record(&root).unwrap());
        let Ok(Walked::Replaced(slot)) = index.walk_into_store(&ctl, meta, false, true) else {
            panic!("the walk failed")
        };
        let store = index.store();
        let before = store.live_count(slot);

        // Two rules more, one rule less.
        let list = use_list(&["<cachedir.tag>", "target <beside> cargo.toml", ".tox"]);
        assert!(index.adopt_exclusions(&ctl, &store, slot, &list));
        let adopted = below_root(&store);
        assert_eq!(
            adopted,
            [
                "app",
                r"app\Cargo.toml",
                "plain",
                r"plain\target",
                r"plain\target\plan.txt",
                "web",
                r"web\node_modules",
                r"web\node_modules\pkg",
                r"web\node_modules\pkg\index.js",
            ]
        );
        assert!(store.live_count(slot) < before + 3, "what is hidden takes no memory");
        assert_eq!(store.volumes()[0].exclusions, list.fingerprint());
        // The same as a walk with the new list, and nothing to do a second time.
        let change = store.compare_exclusions(slot, &list);
        assert!(change.hide.is_empty() && change.show.iter().all(|folder| folder.path.ends_with("tool") || folder.path.ends_with("kept")));
        assert!(index.adopt_exclusions(&ctl, &store, slot, &list));
        assert_eq!(below_root(&store), adopted);
        let meta = index.volume_meta(&ctl, VolumeBackend::Journal, walk::root_record(&root).unwrap());
        assert!(matches!(index.walk_into_store(&ctl, meta, false, true), Ok(Walked::Replaced(_))));
        assert_eq!(below_root(&store), adopted);

        // The first list again: the tagged folders come back with their contents.
        let list = use_list(&["node_modules", ".tox"]);
        assert!(index.adopt_exclusions(&ctl, &store, slot, &list));
        let paths = below_root(&store);
        for shown in [r"tool\blob.bin", r"app\target\out.bin", r"kept\CACHEDIR.TAG"] {
            assert!(paths.iter().any(|path| path == shown), "{shown} is missing in {paths:?}");
        }
        assert!(!paths.iter().any(|path| path.contains("index.js") || path.contains("log.txt")));

        // A stop leaves the volume on the old list, so the next start goes on.
        let list = use_list(&[]);
        ctl.request_stop();
        assert!(!index.adopt_exclusions(&ctl, &store, slot, &list));
        assert_ne!(store.volumes()[0].exclusions, list.fingerprint());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_target_folder_that_an_index_dropped_comes_back_without_a_walk_of_the_volume() {
        let dir = data_dir("adopt-target").canonicalize().unwrap();
        let root = PathBuf::from(dir.to_string_lossy().trim_start_matches(r"\\?\"));
        let tag = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.";
        let write = |name: &str, text: &str| {
            std::fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
            std::fs::write(root.join(name), text).unwrap();
        };
        write(r"app\Cargo.toml", "");
        write(r"app\target\CACHEDIR.TAG", tag);
        write(r"app\target\debug\.cargo-lock", "");
        write(r"app\target\debug\app.exe", "");
        write(r"app\target\debug\deps\app-1a2b.o", "");
        write("notes.txt", "");
        let ctl = VolumeCtl {
            volume_id: "vol-target".into(),
            mount_text: mount_text(&root),
            mount: root.clone(),
            ntfs: true,
            stop: AtomicBool::new(false),
            wake: StopSignal::default(),
            shared: RunShared::new(),
        };
        let index = FileIndex::default();
        // An index that left out the whole folder, by its name or as a cache.
        *index.core.exclusions.write().unwrap() = Arc::new(Exclusions::with_home(&["target"], None));
        let meta = index.volume_meta(&ctl, VolumeBackend::Journal, walk::root_record(&root).unwrap());
        let Ok(Walked::Replaced(slot)) = index.walk_into_store(&ctl, meta, false, true) else {
            panic!("the walk failed")
        };
        let store = index.store();
        assert_eq!(store.live_count(slot), 4);

        // Only a walk of the volume could find this one.
        write("later.txt", "");
        let list = Exclusions::default_list(Path::new(r"C:\data"));
        assert!(index.adopt_exclusions(&ctl, &store, slot, &list));
        let prefix = ctl.mount_text.to_lowercase();
        let mut paths: Vec<String> =
            store.paths_below(&prefix).into_iter().map(|(path, _)| path[prefix.len()..].to_string()).collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "app",
                r"app\Cargo.toml",
                r"app\target",
                r"app\target\CACHEDIR.TAG",
                r"app\target\debug",
                r"app\target\debug\.cargo-lock",
                r"app\target\debug\app.exe",
                "notes.txt",
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_volume_with_no_journal_is_replaced_only_when_its_names_changed() {
        let dir = data_dir("same-names").canonicalize().unwrap();
        let dir = PathBuf::from(dir.to_string_lossy().trim_start_matches(r"\\?\"));
        std::fs::write(dir.join("a.txt"), "").unwrap();
        let ctl = VolumeCtl {
            volume_id: "vol-usb".into(),
            mount_text: mount_text(&dir),
            mount: dir.clone(),
            ntfs: false,
            stop: AtomicBool::new(false),
            wake: StopSignal::default(),
            shared: RunShared::new(),
        };
        let index = FileIndex::default();
        let walk = || index.walk_into_store(&ctl, index.volume_meta(&ctl, VolumeBackend::Walk, 0), true, false);
        assert!(matches!(walk(), Ok(Walked::Replaced(_))));
        let store = index.store();
        let slot = store.volume_slot("vol-usb").unwrap();
        assert!(matches!(walk(), Ok(Walked::Same)));
        assert_eq!(store.live_count(slot), 1);
        std::fs::write(dir.join("b.txt"), "").unwrap();
        assert!(matches!(walk(), Ok(Walked::Replaced(_))));
        assert_eq!(store.live_count(slot), 2);
        // The volume cannot be read: the entries stay.
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(walk().is_err());
        assert_eq!(store.live_count(slot), 2);
    }

    /// F6. A damaged base of a walk volume: the check fails, `rebuild` walks, the
    /// names are the same, and the damaged base stays.
    #[test]
    fn f6_a_rebuild_repairs_a_volume_with_no_journal() {
        let root = data_dir("f6-volume").canonicalize().unwrap();
        let root = PathBuf::from(root.to_string_lossy().trim_start_matches(r"\\?\"));
        for folder in ["one", "two"] {
            std::fs::create_dir(root.join(folder)).unwrap();
            (0..40).for_each(|n| std::fs::write(root.join(folder).join(format!("{folder}-{n}.txt")), "").unwrap());
        }
        let ctl = VolumeCtl {
            volume_id: "vol-usb".into(),
            mount_text: mount_text(&root),
            mount: root.clone(),
            ntfs: false,
            stop: AtomicBool::new(false),
            wake: StopSignal::default(),
            shared: RunShared::new(),
        };
        let data = data_dir("f6-data");
        let index = start(&data);
        let walk = |index: &FileIndex| {
            index.walk_into_store(&ctl, index.volume_meta(&ctl, VolumeBackend::Walk, 0), true, false)
        };
        assert!(matches!(walk(&index), Ok(Walked::Replaced(_))));
        index.save_snapshot("test", false);
        let good = index.store().paths_below("");
        drop(index);
        let path = store::active_snapshot_path(&data).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        // One bit that keeps the number of entries and changes a path.
        let damaged = (40..bytes.len()).step_by(29).find(|&at| {
            let mut bad = bytes.clone();
            bad[at] ^= 1;
            std::fs::write(&path, &bad).unwrap();
            let Ok(store) = FileStore::load_fast(&path) else { return false };
            let paths = store.paths_below("");
            paths.len() == good.len() && paths != good
        });
        assert!(damaged.is_some(), "a place to damage");
        let index = start(&data);
        assert!(FileStore::verify_snapshot(&path).is_err(), "the check finds it");
        // A walk that is not forced sees the same names.
        assert!(matches!(walk(&index), Ok(Walked::Same)));
        // `rebuild` starts the walk thread again, which does this:
        index.forget_last_walk(&ctl);
        assert!(matches!(walk(&index), Ok(Walked::Replaced(_))));
        let after = index.store().paths_below("");
        index.store().save_and_map_in(&data).expect("a full save");
        let next = store::active_snapshot_path(&data).unwrap();
        println!("check after the next full save: {:?}", FileStore::verify_snapshot(&next));
        assert!(after == good, "the damaged base stays");
    }

    /// F7. A save that fails is due again at once, and it writes everything.
    #[test]
    fn f7_a_save_that_fails_waits_before_the_next_try() {
        let dir = data_dir("f7");
        let index = start(&dir);
        let meta = VolumeMeta {
            volume_id: "v".into(),
            mount_path: "C:\\".into(),
            root_record: 5,
            backend: VolumeBackend::Journal,
            journal_id: 1,
            next_usn: 1,
            exclusions: 0,
        };
        let store = index.store();
        let files: Vec<FsNode> = (100..5_000).map(|n| node(n, 5, &format!("file-{n}.txt"), false, false)).collect();
        let slot = store.replace_volume(meta, files);
        index.save_snapshot("test", false);
        // From now on no new snapshot can be published (the disk is full, or the
        // pointer is read-only).
        let pointer = dir.join(SNAPSHOT_CURRENT_FILE);
        std::fs::remove_file(&pointer).unwrap();
        std::fs::create_dir(&pointer).unwrap();
        // This save asks for a new snapshot: the log is gone.
        store.apply(slot, &[FsChange::Remove { record: 100, seq: 1 }]);
        index.save_snapshot("log", false);
        let files = std::fs::read_dir(&dir).unwrap().flatten().map(|entry| entry.path());
        let log = files.into_iter().find(|path| path.extension().is_some_and(|kind| kind == "log"));
        std::fs::remove_file(log.expect("the log")).unwrap();
        store.apply(slot, &[FsChange::Remove { record: 101, seq: 1 }]);
        let Some(old) = Instant::now().checked_sub(SAVE_INTERVAL) else { return };
        *index.core.last_save.lock().unwrap() = old;
        let mut tries = 0;
        while tries < 5 && index.snapshot_due() {
            index.save_snapshot("timer", false);
            tries += 1;
        }
        assert!(tries < 2, "{tries} full writes one after the other: only the 15 s of the loop are between them");
    }

    #[test]
    fn a_walk_of_a_slow_or_broken_volume_rests_longer() {
        let minutes = |minutes: u64| Duration::from_secs(minutes * 60);
        assert_eq!(walk_pause(Duration::from_secs(5), 0), minutes(30));
        assert_eq!(walk_pause(minutes(4), 0), minutes(200));
        assert_eq!(walk_pause(Duration::ZERO, 1), minutes(5));
        assert_eq!(walk_pause(Duration::ZERO, 3), minutes(20));
        assert_eq!(walk_pause(Duration::ZERO, 90), minutes(12 * 60));
    }

    #[test]
    fn a_bad_snapshot_gives_an_empty_store() {
        let dir = data_dir("bad-snapshot");
        std::fs::write(dir.join(SNAPSHOT_FILE), b"not an index").unwrap();
        let index = start(&dir);
        assert_eq!(index.status(&index.store()).1, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cursor_that_moved_alone_is_saved_after_the_quiet_interval() {
        let index = FileIndex::default();
        let Some(old) = Instant::now().checked_sub(QUIET_SAVE_INTERVAL) else { return };
        let recent = old + Duration::from_secs(60);
        // Nothing changed: never due.
        *index.core.last_save.lock().unwrap() = old;
        assert!(!index.snapshot_due());
        // The cursor moved: due when the last save is old enough.
        index.core.cursor_moved.store(true, Ordering::SeqCst);
        assert!(index.snapshot_due());
        *index.core.last_save.lock().unwrap() = recent;
        assert!(!index.snapshot_due());
    }

    #[test]
    fn a_status_read_does_not_supersede_an_active_search() {
        let index = FileIndex::default();
        let generation = index.begin_search();

        assert!(index.status_response().items.is_empty());
        assert_eq!(index.core.search_generation.load(Ordering::Acquire), generation);
    }

    #[test]
    fn the_mount_text_has_one_trailing_backslash() {
        assert_eq!(mount_text(Path::new(r"C:\")), r"C:\");
        assert_eq!(mount_text(Path::new("C:")), r"C:\");
        assert_eq!(mount_text(Path::new(r"D:\Mounts\Disk1")), r"D:\Mounts\Disk1\");
    }

    // --- previews ---

    fn write_png(path: &Path, size: u32) {
        let red = [40, 40, 200, 255].repeat((size * size) as usize);
        std::fs::write(path, crate::pixels::Bitmap::new(size, size, red).unwrap().to_png().unwrap())
            .unwrap();
    }

    #[test]
    fn a_preview_is_decoded_again_only_when_the_file_changed() {
        let dir = data_dir("preview-stamp");
        let path = dir.join("photo.png");
        write_png(&path, 32);
        let text = path.to_string_lossy().to_string();
        let Thumbnail::Read { stamp: Some(stamp), image: Some(_) } = file_thumbnail(&text, None) else {
            panic!("a new picture is decoded");
        };
        assert_eq!(file_thumbnail(&text, Some(stamp)), Thumbnail::Unchanged);

        // An edit in place (the journal reports no data writes).
        write_png(&path, 48);
        let Thumbnail::Read { stamp: Some(edited), image: Some(_) } = file_thumbnail(&text, Some(stamp)) else {
            panic!("an edited picture is decoded again");
        };
        assert_ne!(edited, stamp);

        // A replacement with the same name.
        let other = dir.join("other.png");
        write_png(&other, 48);
        std::fs::rename(&other, &path).unwrap();
        assert!(matches!(file_thumbnail(&text, Some(edited)), Thumbnail::Read { image: Some(_), .. }));

        std::fs::remove_file(&path).unwrap();
        assert_eq!(file_thumbnail(&text, Some(edited)), Thumbnail::Read { stamp: None, image: None });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
