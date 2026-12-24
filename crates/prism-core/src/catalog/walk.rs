//! The file-system walk of catalog v2. It lists every folder of a volume with
//! `GetFileInformationByHandleEx` and sends one `FsNode` per entry to a sink.
//!
//! On NTFS each entry carries its file id (FRN): `record` = low 48 bits,
//! `seq` = high 16 bits. The journal source (`journal.rs`) names entries by the
//! same numbers. A volume that is not NTFS (or has no journal) is walked with
//! synthetic record numbers: the root is 0, then 1, 2, ... and `seq` is 0.
//!
//! Rules kept from the old scanner:
//! - junctions and symlinks are leaves (no descent);
//! - cloud placeholder folders (OneDrive and so on) are descended;
//! - the walk runs in Windows background mode: other programs get the disk and
//!   the CPU first.
//!
//! A folder is sent when it is listed, with its contents after it: only then is
//! it known whether it is a tagged cache (`exclusions.rs`). When more than one
//! thread runs, a folder can still reach the sink before its parent.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, ERROR_PATH_NOT_FOUND,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FileFullDirectoryInfo, FileIdExtdDirectoryInfo, FileIdInfo,
    GetFileInformationByHandleEx, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::SystemServices::{IO_REPARSE_TAG_CLOUD, IO_REPARSE_TAG_CLOUD_MASK};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadInformation, SetThreadPriority, ThreadPowerThrottling,
    THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END,
    THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    THREAD_POWER_THROTTLING_STATE,
};

use crate::win32::wide;
use super::exclusions::{is_cache_tag, is_neighbor, Folder, CACHE_TAG_FILE};
use super::store::{split_frn, FsNode};

pub use super::exclusions::Exclusions;

// ---------------------------------------------------------------------------
// Walk
// ---------------------------------------------------------------------------

/// What one walk did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalkStats {
    /// Nodes sent to the sink.
    pub entries: u64,
    /// Folders listed.
    pub folders: u64,
    /// Folders skipped or not listed to the end: access denied, or an
    /// enumeration that stopped early (their listed part is still sent).
    pub denied: u64,
    pub ms: u64,
}

/// Threads of a background walk (`walk_volume`).
pub const WALK_THREADS: usize = 3;

/// Threads of the first build of an index. More of them only wait for each
/// other in the file system: 12 threads take 1.7 times the CPU cycles of 6, for
/// the same time (generated tree, 1,265 folders).
pub fn first_build_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |cores| cores.get() / 2).clamp(2, 6)
}

/// Configuration for a volume walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalkOptions {
    pub threads: usize,
    /// When `true`, workers also run under Windows EcoQoS (at the speed that
    /// saves power). The first build of an index does not: a person waits for it.
    pub background_throttle: bool,
    pub synthetic: bool,
}

impl Default for WalkOptions {
    fn default() -> Self {
        Self {
            threads: WALK_THREADS,
            background_throttle: true,
            synthetic: false,
        }
    }
}

/// Nodes a worker collects before it sends them to the consumer.
const SEND_BATCH: usize = 4096;

/// Bytes of the listing buffer of one worker: fewer kernel round trips on large folders.
const READ_BUFFER_BYTES: usize = 256 * 1024;

/// How the walk numbers the entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdMode {
    /// The file id of the file system (NTFS).
    Frn,
    /// Counter numbers: root 0, then 1, 2, ...
    Synthetic,
}

/// Walks an NTFS volume (or any folder of it). Every entry carries its FRN.
/// `sink` is called on the calling thread. Returns an error if the volume
/// cannot give file ids, or when `cancel` is set.
pub fn walk_volume(
    root: &Path,
    exclusions: &Exclusions,
    cancel: &AtomicBool,
    sink: &mut dyn FnMut(FsNode),
) -> Result<WalkStats, String> {
    walk_volume_options(root, exclusions, cancel, WalkOptions::default(), sink)
}

/// Walks a volume that is not NTFS (or has no journal). The entries get
/// synthetic record numbers: the root is 0, then 1, 2, ... and `seq` is 0.
pub fn walk_volume_synthetic(
    root: &Path,
    exclusions: &Exclusions,
    cancel: &AtomicBool,
    sink: &mut dyn FnMut(FsNode),
) -> Result<WalkStats, String> {
    walk_volume_options(
        root,
        exclusions,
        cancel,
        WalkOptions { synthetic: true, ..WalkOptions::default() },
        sink,
    )
}

/// `walk_volume` or `walk_volume_synthetic` with a chosen thread count.
pub fn walk_volume_threads(
    root: &Path,
    exclusions: &Exclusions,
    cancel: &AtomicBool,
    threads: usize,
    synthetic: bool,
    sink: &mut dyn FnMut(FsNode),
) -> Result<WalkStats, String> {
    walk_volume_options(
        root,
        exclusions,
        cancel,
        WalkOptions { threads, background_throttle: true, synthetic },
        sink,
    )
}

/// Walks `root` with explicit `options`, delivering nodes to `sink`.
pub fn walk_volume_options(
    root: &Path,
    exclusions: &Exclusions,
    cancel: &AtomicBool,
    options: WalkOptions,
    sink: &mut dyn FnMut(FsNode),
) -> Result<WalkStats, String> {
    let (sender, receiver) = sync_channel::<Vec<FsNode>>(32);
    std::thread::scope(|scope| {
        let walker = scope.spawn(move || {
            walk_volume_to_sender(root, exclusions, cancel, options, sender, None, &AtomicU64::new(0))
        });
        for batch in receiver {
            for node in batch {
                sink(node);
            }
        }
        walker.join().map_err(|_| "walk thread panicked".to_string())?
    })
}

/// The record number of a folder (for a volume root on NTFS: 5).
pub fn root_record(root: &Path) -> Result<u64, String> {
    folder_id(root).map(|id| split_frn(id).0)
}

/// The file id of a folder: its record number and its sequence number.
pub(super) fn folder_id(root: &Path) -> Result<u64, String> {
    let wide = wide(&win32_long_path(&display_root(root)));
    // SAFETY: `wide` is NUL-terminated and outlives the call.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_READ_ATTRIBUTES.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .map_err(|error| format!("open {}: {error}", root.display()))?;
    let mut info = FILE_ID_INFO::default();
    // SAFETY: `info` is writable for its whole size.
    let result = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    // SAFETY: `handle` was opened above and is closed once.
    let _ = unsafe { CloseHandle(handle) };
    result.map_err(|error| format!("read the file id of {}: {error}", root.display()))?;
    Ok(u64::from_le_bytes(info.FileId.Identifier[..8].try_into().unwrap()))
}

/// A folder to list.
struct WorkItem {
    /// Its display path, with no separator at the end.
    path: String,
    record: u64,
    /// What its own node needs. The root of a walk of a volume has no node.
    own: Option<OwnNode>,
}

struct OwnNode {
    seq: u16,
    parent_record: u64,
    /// Where the name starts in the path.
    name_at: usize,
}

impl WorkItem {
    fn node(&self, excluded: bool) -> Option<FsNode> {
        self.own.as_ref().map(|own| FsNode {
            record: self.record,
            seq: own.seq,
            parent_record: own.parent_record,
            name: self.path[own.name_at..].to_string(),
            is_dir: true,
            excluded,
            link: false,
        })
    }
}

struct Queue {
    items: Vec<WorkItem>,
    /// Workers currently holding work (processing or with non-empty local stacks).
    active: usize,
    /// Workers currently blocked inside `wake.wait_timeout`.
    waiters: usize,
}

struct Ctx<'a> {
    exclusions: &'a Exclusions,
    cancel: &'a AtomicBool,
    background_throttle: bool,
    progress: Option<&'a AtomicU64>,
    queue: Mutex<Queue>,
    wake: Condvar,
    /// Approximate count of idle workers waiting for work (checked lock-free).
    idle_workers: AtomicUsize,
    /// Set on cancel, on a fatal error, or when the consumer is gone.
    stop: AtomicBool,
    fatal: Mutex<Option<String>>,
    /// For a volume that gives no file ids.
    synthetic: Option<Synthetic<'a>>,
    entries: AtomicU64,
    folders: AtomicU64,
    denied: AtomicU64,
}

/// What a walk without file ids keeps instead.
struct Synthetic<'a> {
    /// The next record number.
    next: AtomicU64,
    digest: &'a AtomicU64,
}

impl Synthetic<'_> {
    /// Adds the entries of a folder to the digest, and gives the first of their
    /// record numbers. The sum does not depend on the order of the folders.
    fn take(&self, folder: &str, entries: &[RawEntry]) -> u64 {
        let hash = |start: u64, bytes: &[u8]| {
            bytes.iter().fold(start, |hash, &byte| (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3))
        };
        let folder = hash(0xcbf2_9ce4_8422_2325, folder.as_bytes());
        let sum = entries.iter().fold(0u64, |sum, entry| {
            let kind = entry.attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
            let entry = hash(hash(folder, entry.name.as_bytes()), &[0xff, u8::from(kind), u8::from(entry.excluded)]);
            sum.wrapping_add(entry)
        });
        self.digest.fetch_add(sum, Ordering::Relaxed);
        self.next.fetch_add(entries.len() as u64, Ordering::Relaxed)
    }
}

impl Ctx<'_> {
    fn halt(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.wake.notify_all();
    }

    /// Ends the walk with this error, or with the one that came before it.
    fn fail(&self, message: String) {
        self.fatal.lock().unwrap().get_or_insert(message);
        self.halt();
    }

    fn should_stop(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.cancel.load(Ordering::Relaxed)
    }
}

/// Walks `root`, sending worker batches directly into `sender` (one channel,
/// zero re-batching). Updates `progress` once per flushed batch when provided.
/// A synthetic walk adds to `digest` a number that says which names it found
/// where: two walks with the same digest found the same tree.
pub fn walk_volume_to_sender(
    root: &Path,
    exclusions: &Exclusions,
    cancel: &AtomicBool,
    options: WalkOptions,
    sender: SyncSender<Vec<FsNode>>,
    progress: Option<&AtomicU64>,
    digest: &AtomicU64,
) -> Result<WalkStats, String> {
    let started = Instant::now();
    let mode = if options.synthetic { IdMode::Synthetic } else { IdMode::Frn };
    let path = display_root(root);
    let record = match mode {
        IdMode::Frn => root_record(root)?,
        IdMode::Synthetic => 0,
    };
    let ctx = Ctx {
        exclusions,
        cancel,
        background_throttle: options.background_throttle,
        progress,
        queue: Mutex::new(Queue { items: Vec::new(), active: 0, waiters: 0 }),
        wake: Condvar::new(),
        idle_workers: AtomicUsize::new(0),
        stop: AtomicBool::new(false),
        fatal: Mutex::new(None),
        synthetic: options.synthetic.then(|| Synthetic { next: AtomicU64::new(1), digest }),
        entries: AtomicU64::new(0),
        folders: AtomicU64::new(0),
        denied: AtomicU64::new(0),
    };

    ctx.queue.lock().unwrap().items.push(WorkItem { path, record, own: None });
    std::thread::scope(|scope| {
        for _ in 0..options.threads.max(1) {
            let sender = sender.clone();
            let ctx = &ctx;
            scope.spawn(move || worker(ctx, sender));
        }
        drop(sender);
    });

    if cancel.load(Ordering::Relaxed) {
        return Err("walk cancelled".to_string());
    }
    if let Some(message) = ctx.fatal.lock().unwrap().take() {
        return Err(message);
    }
    Ok(WalkStats {
        entries: ctx.entries.load(Ordering::Relaxed),
        folders: ctx.folders.load(Ordering::Relaxed),
        denied: ctx.denied.load(Ordering::Relaxed),
        ms: started.elapsed().as_millis() as u64,
    })
}

struct WorkerScratch {
    buffer: Vec<u64>,
    raw_entries: Vec<RawEntry>,
    wide_path: Vec<u16>,
    utf16_units: Vec<u16>,
    lower_path: String,
    lower_name: String,
    /// The file id of the listed folder itself. 0 when the listing has none.
    own_id: u64,
}

impl WorkerScratch {
    fn new(buffer_bytes: usize) -> Self {
        Self {
            buffer: vec![0u64; buffer_bytes / 8],
            raw_entries: Vec::with_capacity(256),
            wide_path: Vec::with_capacity(260),
            utf16_units: Vec::with_capacity(260),
            lower_path: String::with_capacity(260),
            lower_name: String::with_capacity(128),
            own_id: 0,
        }
    }
}

/// One walk thread: walks subtrees on a local DFS stack (avoiding global queue
/// contention and keeping parent/child nodes ordered in each batch), spilling
/// shallowest folders to the shared queue whenever another worker is idle.
fn worker(ctx: &Ctx<'_>, sender: SyncSender<Vec<FsNode>>) {
    let _priority = BackgroundGuard::new(ctx.background_throttle);
    let mut scratch = WorkerScratch::new(READ_BUFFER_BYTES);
    let mut pending: Vec<FsNode> = Vec::with_capacity(SEND_BATCH);
    let mut local: Vec<WorkItem> = Vec::with_capacity(64);
    let mut busy = false;
    loop {
        if ctx.should_stop() {
            if busy {
                let mut queue = ctx.queue.lock().unwrap();
                queue.active -= 1;
                if queue.waiters > 0 {
                    ctx.wake.notify_all();
                }
            }
            flush(&sender, &mut pending, ctx);
            return;
        }

        let item = if let Some(item) = local.pop() {
            item
        } else {
            let mut queue = ctx.queue.lock().unwrap();
            if busy {
                queue.active -= 1;
            }
            loop {
                if ctx.should_stop() {
                    if queue.waiters > 0 {
                        ctx.wake.notify_all();
                    }
                    drop(queue);
                    flush(&sender, &mut pending, ctx);
                    return;
                }
                if let Some(item) = queue.items.pop() {
                    queue.active += 1;
                    busy = true;
                    break item;
                }
                if queue.active == 0 {
                    if queue.waiters > 0 {
                        ctx.wake.notify_all();
                    }
                    drop(queue);
                    flush(&sender, &mut pending, ctx);
                    return;
                }
                // Nothing to take now: send what this worker holds, then wait.
                drop(queue);
                flush(&sender, &mut pending, ctx);
                queue = ctx.queue.lock().unwrap();
                if queue.items.is_empty() && queue.active > 0 && !ctx.should_stop() {
                    queue.waiters += 1;
                    ctx.idle_workers.fetch_add(1, Ordering::Relaxed);
                    queue = ctx
                        .wake
                        .wait_timeout(queue, Duration::from_millis(200))
                        .unwrap()
                        .0;
                    ctx.idle_workers.fetch_sub(1, Ordering::Relaxed);
                    queue.waiters -= 1;
                }
            }
        };

        process_folder(ctx, &item, &mut scratch, &mut pending, &mut local);

        // Spill the shallowest half of our local stack whenever another worker
        // is idle so large subtrees fan out immediately without lock churn.
        if local.len() > 1 && ctx.idle_workers.load(Ordering::Relaxed) > 0 {
            let spill_count = local.len() / 2;
            let mut queue = ctx.queue.lock().unwrap();
            queue.items.extend(local.drain(..spill_count));
            if queue.waiters > 0 {
                if spill_count == 1 {
                    ctx.wake.notify_one();
                } else {
                    ctx.wake.notify_all();
                }
            }
        }
        if pending.len() >= SEND_BATCH {
            flush(&sender, &mut pending, ctx);
        }
    }
}

fn flush(sender: &SyncSender<Vec<FsNode>>, pending: &mut Vec<FsNode>, ctx: &Ctx<'_>) {
    if pending.is_empty() {
        return;
    }
    let count = pending.len() as u64;
    let batch = std::mem::replace(pending, Vec::with_capacity(SEND_BATCH));
    if sender.send(batch).is_err() {
        // The consumer is gone.
        ctx.halt();
        return;
    }
    ctx.entries.fetch_add(count, Ordering::Relaxed);
    if let Some(progress) = ctx.progress {
        progress.fetch_add(count, Ordering::Relaxed);
    }
}

fn write_lowercase(input: &str, out: &mut String) {
    out.clear();
    if input.is_ascii() {
        out.reserve(input.len());
        for byte in input.bytes() {
            out.push(byte.to_ascii_lowercase() as char);
        }
    } else {
        for ch in input.chars() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
}

/// Lists one folder for a worker, and counts what happened.
fn process_folder(
    ctx: &Ctx<'_>,
    item: &WorkItem,
    scratch: &mut WorkerScratch,
    pending: &mut Vec<FsNode>,
    children: &mut Vec<WorkItem>,
) {
    match visit(item, ctx.exclusions, ctx.synthetic.as_ref(), scratch, pending, children) {
        FolderRead::Listed { complete } => {
            ctx.folders.fetch_add(1, Ordering::Relaxed);
            if !complete {
                ctx.denied.fetch_add(1, Ordering::Relaxed);
            }
        }
        // The volume went away or is locked: an empty index would be wrong.
        FolderRead::Gone | FolderRead::Denied if item.own.is_none() => {
            ctx.fail(format!("{}: cannot read the folder", item.path));
        }
        // Removed since its parent was listed.
        FolderRead::Gone => {}
        FolderRead::Denied => {
            ctx.denied.fetch_add(1, Ordering::Relaxed);
        }
        FolderRead::Unsupported => {
            ctx.fail(format!("{}: the volume does not give file ids; use the synthetic walk", item.path));
        }
    }
}

/// Lists one folder. Its own node goes to `nodes`, then the entries that the
/// walk does not enter. The folders to enter go to `children`: each sends its
/// own node when its turn comes. `synthetic` gives the record numbers of a
/// volume that has none.
fn visit(
    item: &WorkItem,
    exclusions: &Exclusions,
    synthetic: Option<&Synthetic<'_>>,
    scratch: &mut WorkerScratch,
    nodes: &mut Vec<FsNode>,
    children: &mut Vec<WorkItem>,
) -> FolderRead {
    let mode = if synthetic.is_some() { IdMode::Synthetic } else { IdMode::Frn };
    let read = list_folder(&item.path, mode, usize::MAX, scratch);
    match read {
        FolderRead::Gone | FolderRead::Unsupported => return read,
        FolderRead::Denied => {
            nodes.extend(item.node(false));
            return read;
        }
        FolderRead::Listed { .. } => {}
    }
    scratch.lower_path.clear();
    if item.own.is_some()
        && scratch.raw_entries.iter().any(|entry| entry.name.eq_ignore_ascii_case(CACHE_TAG_FILE))
    {
        write_lowercase(&item.path, &mut scratch.lower_path);
        let folder = Folder {
            path: &scratch.lower_path,
            name: scratch.lower_path.rsplit('\\').next().unwrap_or_default(),
            has_neighbor: &|_| false,
        };
        if exclusions.takes_tagged(&folder) && is_cache_tag(&Path::new(&item.path).join(CACHE_TAG_FILE)) {
            nodes.extend(item.node(true));
            return read;
        }
    }
    nodes.extend(item.node(false));

    // First the rules, while every neighbor is still in the list.
    for index in 0..scratch.raw_entries.len() {
        if scratch.raw_entries[index].attributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
            continue;
        }
        write_lowercase(&scratch.raw_entries[index].name, &mut scratch.lower_name);
        if !exclusions.has_rule_for(&scratch.lower_name) {
            continue;
        }
        if scratch.lower_path.is_empty() {
            write_lowercase(&item.path, &mut scratch.lower_path);
        }
        let parent_length = scratch.lower_path.len();
        scratch.lower_path.push('\\');
        scratch.lower_path.push_str(&scratch.lower_name);
        let entries = &scratch.raw_entries;
        let excluded = exclusions.is_excluded(&Folder {
            path: &scratch.lower_path,
            name: &scratch.lower_name,
            has_neighbor: &|wanted| entries.iter().any(|entry| is_neighbor(wanted, &entry.name)),
        });
        scratch.lower_path.truncate(parent_length);
        scratch.raw_entries[index].excluded = excluded;
    }

    let first_number = synthetic.map(|synthetic| synthetic.take(&item.path, &scratch.raw_entries));
    for (index, entry) in scratch.raw_entries.drain(..).enumerate() {
        let (record, seq) = match first_number {
            Some(first) => (first + index as u64, 0),
            None => split_frn(entry.id),
        };
        let is_dir = entry.attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
        let link = is_dir && is_link_folder(entry.attributes, entry.reparse_tag);
        if is_dir && !link && !entry.excluded {
            let name_at = item.path.len() + 1;
            let mut path = String::with_capacity(name_at + entry.name.len());
            path.push_str(&item.path);
            path.push('\\');
            path.push_str(&entry.name);
            let own = Some(OwnNode { seq, parent_record: item.record, name_at });
            children.push(WorkItem { path, record, own });
            continue;
        }
        nodes.push(FsNode {
            record,
            seq,
            parent_record: item.record,
            name: entry.name,
            is_dir,
            excluded: entry.excluded,
            link,
        });
    }
    read
}

/// Bytes of the listing buffer that a `FolderReader` keeps.
const READER_BUFFER_BYTES: usize = 64 * 1024;

/// Folders that a `FolderReader` lists before it goes to background mode: for
/// a small walk the switch costs more than the walk.
const FOREGROUND_FOLDERS: usize = 32;

/// Reads folders on the calling thread. The journal reader keeps one: a build
/// or a download makes thousands of new folders, and most hold a few entries.
pub struct FolderReader {
    scratch: WorkerScratch,
    work: Vec<WorkItem>,
}

impl Default for FolderReader {
    fn default() -> Self {
        Self { scratch: WorkerScratch::new(READER_BUFFER_BYTES), work: Vec::new() }
    }
}

impl FolderReader {
    /// Appends the folder and everything below it to `nodes`, each folder before
    /// its contents. `folder` is its node, `path` its place. When the folder
    /// is a tagged cache, its node says so and nothing follows. When another
    /// folder is at `path` now, or none, nothing is added. False when `cancel`
    /// is set: `nodes` is then not complete.
    pub fn walk(
        &mut self,
        path: &str,
        folder: &FsNode,
        exclusions: &Exclusions,
        cancel: &AtomicBool,
        nodes: &mut Vec<FsNode>,
    ) -> bool {
        self.work.clear();
        self.work.push(WorkItem {
            path: path.to_string(),
            record: folder.record,
            own: Some(OwnNode {
                seq: folder.seq,
                parent_record: folder.parent_record,
                name_at: path.rfind('\\').map_or(0, |at| at + 1),
            }),
        });
        let first = nodes.len();
        let mut folders = 0;
        let mut _background = None;
        while let Some(item) = self.work.pop() {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            visit(&item, exclusions, None, &mut self.scratch, nodes, &mut self.work);
            let own_id = self.scratch.own_id;
            if folders == 0 && own_id != 0 && split_frn(own_id) != (folder.record, folder.seq) {
                nodes.truncate(first);
                return true;
            }
            folders += 1;
            if folders == FOREGROUND_FOLDERS {
                _background = Some(BackgroundGuard::new(true));
            }
        }
        true
    }

    /// The entries of one folder as nodes, with no look at the exclusions. A
    /// large folder is not read to the end: about `limit` entries are enough.
    /// Nothing when the folder at `path` is not `folder_record`.
    pub fn list(&mut self, path: &str, folder_record: u64, limit: usize) -> Vec<FsNode> {
        if !matches!(list_folder(path, IdMode::Frn, limit, &mut self.scratch), FolderRead::Listed { .. }) {
            return Vec::new();
        }
        // The listing of a volume root does not name the root itself.
        let own = match self.scratch.own_id {
            0 => root_record(Path::new(path)).unwrap_or_default(),
            id => split_frn(id).0,
        };
        if own != folder_record {
            return Vec::new();
        }
        let node = |entry: RawEntry| {
            let (record, seq) = split_frn(entry.id);
            let is_dir = entry.attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
            FsNode {
                record,
                seq,
                parent_record: folder_record,
                name: entry.name,
                is_dir,
                excluded: false,
                link: is_dir && is_link_folder(entry.attributes, entry.reparse_tag),
            }
        };
        self.scratch.raw_entries.drain(..).map(node).collect()
    }
}

/// True for a junction, a symlink or a mount point folder: a reparse folder
/// that is not a cloud placeholder (see `is_cloud_reparse_tag`). A walk does
/// not enter it.
pub(super) fn is_link_folder(attributes: u32, tag: u32) -> bool {
    attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 && !is_cloud_reparse_tag(tag)
}

/// Cloud-sync placeholder roots (OneDrive and friends) surface as reparse
/// points, but they hold the user's real files: they are descended. Every
/// other reparse folder (junction, symlink, mount point) stays a leaf, so no
/// subtree is walked twice and no link loop can happen.
fn is_cloud_reparse_tag(tag: u32) -> bool {
    (tag & !IO_REPARSE_TAG_CLOUD_MASK) == IO_REPARSE_TAG_CLOUD
}

// ---------------------------------------------------------------------------
// Folder listing
// ---------------------------------------------------------------------------

/// One entry of a folder listing (without `.` and `..`).
#[derive(Debug, PartialEq, Eq)]
struct RawEntry {
    name: String,
    attributes: u32,
    /// The reparse tag when `attributes` has `FILE_ATTRIBUTE_REPARSE_POINT`.
    reparse_tag: u32,
    /// Low 64 bits of the file id. 0 when the listing has no ids.
    id: u64,
    /// Set after the listing: a rule leaves this folder out.
    excluded: bool,
}

#[derive(Clone, Copy)]
enum FolderRead {
    Listed { complete: bool },
    /// The folder does not exist (any more).
    Gone,
    /// The folder exists and cannot be opened.
    Denied,
    /// The volume does not support the listing class that gives file ids.
    Unsupported,
}

/// Byte offsets in one directory-information record.
struct Layout {
    /// Offset of `FileName`.
    header: usize,
    /// Offset of the reparse tag.
    tag: usize,
    /// Offset of the 128-bit file id, if the class has one.
    id: Option<usize>,
}

/// `FILE_ID_EXTD_DIR_INFO`: file id (128 bit) and `ReparsePointTag`.
const LAYOUT_EXTD: Layout = Layout { header: 88, tag: 68, id: Some(72) };
/// `FILE_FULL_DIR_INFO`: no id; `EaSize` holds the reparse tag.
const LAYOUT_FULL: Layout = Layout { header: 68, tag: 64, id: None };

/// Offsets that every class shares.
const OFFSET_ATTRIBUTES: usize = 56;
const OFFSET_NAME_LENGTH: usize = 60;

/// How the parse of one buffer ended.
#[derive(Debug, PartialEq, Eq)]
enum ParseEnd {
    /// All entries of the buffer were read.
    Done,
    /// The buffer is not valid, or the listing repeats itself.
    Stopped,
}

/// Decodes UTF-16LE bytes into a `String`, using a fast ASCII path without
/// allocating an intermediate `Vec<u16>`.
fn decode_utf16le_name(raw: &[u8], scratch: &mut Vec<u16>) -> String {
    let pairs = raw.as_chunks::<2>().0;
    if pairs.iter().all(|pair| pair[1] == 0 && pair[0] < 0x80) {
        let mut name = String::with_capacity(pairs.len());
        for pair in pairs {
            name.push(pair[0] as char);
        }
        return name;
    }
    scratch.clear();
    scratch.reserve(pairs.len());
    for pair in pairs {
        scratch.push(u16::from_le_bytes(*pair));
    }
    String::from_utf16_lossy(scratch)
}

#[cfg(test)]
fn parse_buffer(
    bytes: &[u8],
    layout: &Layout,
    entries: &mut Vec<RawEntry>,
    repeats: &mut u32,
) -> ParseEnd {
    parse_buffer_with_scratch(bytes, layout, entries, repeats, &mut Vec::new(), &mut 0)
}

/// Reads the entries of one filled buffer. `repeats` counts the entries that
/// equal the one before them.
///
/// NTFS enumeration can return the same entry again and again when the folder
/// changes at the same time (database folders, browser caches, temp churn). A
/// listing that repeats an entry 4 times in a row is stopped.
fn parse_buffer_with_scratch(
    bytes: &[u8],
    layout: &Layout,
    entries: &mut Vec<RawEntry>,
    repeats: &mut u32,
    utf16_scratch: &mut Vec<u16>,
    own_id: &mut u64,
) -> ParseEnd {
    let mut offset = 0usize;
    loop {
        let Some(header_end) = offset.checked_add(layout.header) else {
            return ParseEnd::Stopped;
        };
        if header_end > bytes.len() || !offset.is_multiple_of(8) {
            return ParseEnd::Stopped;
        }
        let record = &bytes[offset..];
        let next = read_u32(record, 0) as usize;
        let attributes = read_u32(record, OFFSET_ATTRIBUTES);
        let name_bytes = read_u32(record, OFFSET_NAME_LENGTH) as usize;
        let name_end = header_end.checked_add(name_bytes);
        if !name_bytes.is_multiple_of(2) || name_end.is_none_or(|end| end > bytes.len()) {
            return ParseEnd::Stopped;
        }
        let raw_name = &bytes[header_end..header_end + name_bytes];
        let is_self = raw_name == [b'.', 0];
        let is_parent = raw_name == [b'.', 0, b'.', 0];
        if is_self {
            *own_id = layout.id.map_or(0, |at| read_u64(record, at));
        }
        if !is_self && !is_parent {
            let name = decode_utf16le_name(raw_name, utf16_scratch);
            if entries.last().is_some_and(|last| last.name == name) {
                *repeats += 1;
                if *repeats >= 4 {
                    return ParseEnd::Stopped;
                }
            } else {
                *repeats = 0;
                entries.push(RawEntry {
                    name,
                    attributes,
                    reparse_tag: read_u32(record, layout.tag),
                    id: layout.id.map_or(0, |at| read_u64(record, at)),
                    excluded: false,
                });
            }
        }
        if next == 0 {
            return ParseEnd::Done;
        }
        // The step is a multiple of 8, and it must stay in the buffer.
        let Some(next_offset) = offset.checked_add(next) else {
            return ParseEnd::Stopped;
        };
        if next < 8 || !next.is_multiple_of(8) || next_offset > bytes.len() {
            return ParseEnd::Stopped;
        }
        offset = next_offset;
    }
}

/// Reads at `offset`; 0 when the bytes are missing (the caller checked the header).
fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    bytes
        .get(offset..offset + 4)
        .and_then(|raw| raw.try_into().ok())
        .map_or(0, u32::from_le_bytes)
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    bytes
        .get(offset..offset + 8)
        .and_then(|raw| raw.try_into().ok())
        .map_or(0, u64::from_le_bytes)
}

/// Encodes `dir` as a NUL-terminated `\\?\` long path into `out` without allocating.
fn encode_win32_long_path(dir: &str, out: &mut Vec<u16>) {
    out.clear();
    let trimmed = dir.trim_end_matches(['\\', '/']);
    let (prefix, body): (&str, &str) = if trimmed.starts_with(r"\\?\") {
        ("", trimmed)
    } else if let Some(stripped) = trimmed.strip_prefix(r"\\") {
        (r"\\?\UNC\", stripped)
    } else {
        (r"\\?\", trimmed)
    };
    out.extend(prefix.encode_utf16());
    out.extend(body.encode_utf16());
    out.push(b'\\' as u16);
    out.push(0);
}

/// Lists `path` into `scratch.raw_entries`, reusing worker buffers across
/// folders. It stops after the read that brings `limit` entries.
fn list_folder(path: &str, mode: IdMode, limit: usize, scratch: &mut WorkerScratch) -> FolderRead {
    encode_win32_long_path(path, &mut scratch.wide_path);
    // SAFETY: `scratch.wide_path` is NUL-terminated and outlives the call.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(scratch.wide_path.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    let handle = match handle {
        Ok(handle) => handle,
        Err(error) => {
            let code = error.code();
            return if code == ERROR_FILE_NOT_FOUND.to_hresult()
                || code == ERROR_PATH_NOT_FOUND.to_hresult()
            {
                FolderRead::Gone
            } else {
                FolderRead::Denied
            };
        }
    };
    let (class, layout) = match mode {
        IdMode::Frn => (FileIdExtdDirectoryInfo, &LAYOUT_EXTD),
        IdMode::Synthetic => (FileFullDirectoryInfo, &LAYOUT_FULL),
    };
    scratch.raw_entries.clear();
    scratch.own_id = 0;
    let mut complete = true;
    let mut repeats = 0u32;
    let mut first_read = true;
    let mut unsupported = false;
    let buffer_bytes = scratch.buffer.len() * 8;
    loop {
        // SAFETY: `scratch.buffer` is writable for its whole length and 8-byte aligned.
        let read = unsafe {
            GetFileInformationByHandleEx(
                handle,
                class,
                scratch.buffer.as_mut_ptr().cast(),
                buffer_bytes as u32,
            )
        };
        if let Err(error) = read {
            let code = error.code();
            if code != ERROR_NO_MORE_FILES.to_hresult() {
                // 1 = invalid function, 50 = not supported, 87 = invalid parameter.
                let win32 = code.0 as u32 & 0xffff;
                if first_read && matches!(win32, 1 | 50 | 87) {
                    unsupported = true;
                } else {
                    complete = false;
                }
            }
            break;
        }
        first_read = false;
        // SAFETY: `scratch.buffer` was filled by the call above; the slice covers it.
        let bytes =
            unsafe { std::slice::from_raw_parts(scratch.buffer.as_ptr().cast::<u8>(), buffer_bytes) };
        if parse_buffer_with_scratch(
            bytes,
            layout,
            &mut scratch.raw_entries,
            &mut repeats,
            &mut scratch.utf16_units,
            &mut scratch.own_id,
        ) == ParseEnd::Stopped
            || scratch.raw_entries.len() >= limit
        {
            complete = false;
            break;
        }
    }
    // SAFETY: `handle` was opened above and is closed once.
    let _ = unsafe { CloseHandle(handle) };
    if unsupported {
        FolderRead::Unsupported
    } else {
        FolderRead::Listed { complete }
    }
}

// ---------------------------------------------------------------------------
// Paths and thread priority
// ---------------------------------------------------------------------------

/// The root as the walk writes it: no `\\?\` prefix, no trailing separator.
/// The walk builds child paths as `<this>\<name>`.
fn display_root(root: &Path) -> String {
    let text = root.to_string_lossy();
    let text = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        text.into_owned()
    };
    text.trim_end_matches(['\\', '/']).to_string()
}

/// `dir` as a `\\?\` path that ends with a separator (a bare `\\?\C:` would
/// name the volume, not its root folder).
fn win32_long_path(dir: &str) -> String {
    let trimmed = dir.trim_end_matches(['\\', '/']);
    if trimmed.starts_with(r"\\?\") {
        format!("{trimmed}\\")
    } else if let Some(stripped) = trimmed.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{stripped}\")
    } else {
        format!(r"\\?\{trimmed}\")
    }
}

/// File enumeration is background work. For its duration a thread runs in
/// Windows background mode: its disk reads wait for the reads of other programs,
/// and it gets the CPU time that nothing else wants. On a quiet PC that costs no
/// time. With `efficient` it also runs under power throttling (EcoQoS): the
/// scheduler then uses the speed and the cores that save power.
struct BackgroundGuard {
    efficient: bool,
}

impl BackgroundGuard {
    fn new(efficient: bool) -> Self {
        // SAFETY: the pseudo handle of the current thread is always valid.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
        if efficient {
            Self::throttle(THREAD_POWER_THROTTLING_EXECUTION_SPEED);
        }
        Self { efficient }
    }

    fn throttle(state_mask: u32) {
        let state = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: state_mask,
        };
        // SAFETY: the pseudo handle of the current thread is always valid, and
        // `state` is a plain struct that outlives the call.
        let _ = unsafe {
            SetThreadInformation(
                GetCurrentThread(),
                ThreadPowerThrottling,
                (&state as *const THREAD_POWER_THROTTLING_STATE).cast(),
                std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
            )
        };
    }
}

impl Drop for BackgroundGuard {
    fn drop(&mut self) {
        if self.efficient {
            Self::throttle(0);
        }
        // SAFETY: the pseudo handle of the current thread is always valid.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) };
    }
}

#[cfg(test)]
mod tests {
    use super::super::store::make_frn;
    use super::*;

    #[test]
    fn frn_splits_into_record_and_sequence() {
        let frn = 0x0003_0000_0000_1234u64;
        assert_eq!(split_frn(frn), (0x1234, 3));
        assert_eq!(make_frn(0x1234, 3), frn);
        assert_eq!(split_frn(make_frn(super::super::store::RECORD_MASK, u16::MAX)), (super::super::store::RECORD_MASK, u16::MAX));
    }

    #[test]
    fn the_root_is_written_without_prefix_or_trailing_separator() {
        assert_eq!(display_root(Path::new(r"C:\")), "C:");
        assert_eq!(display_root(Path::new(r"\\?\C:\Users\Hi\")), r"C:\Users\Hi");
        assert_eq!(display_root(Path::new(r"\\?\UNC\srv\share")), r"\\srv\share");
        assert_eq!(win32_long_path("C:"), r"\\?\C:\");
        assert_eq!(win32_long_path(r"\\srv\share"), r"\\?\UNC\srv\share\");
    }

    #[test]
    fn only_reparse_folders_that_are_not_cloud_placeholders_are_links() {
        let reparse = FILE_ATTRIBUTE_REPARSE_POINT.0;
        assert!(is_link_folder(reparse | FILE_ATTRIBUTE_DIRECTORY.0, 0xA000_0003)); // mount point
        assert!(is_link_folder(reparse, 0xA000_000C)); // symlink
        assert!(!is_link_folder(reparse, IO_REPARSE_TAG_CLOUD | 0x3000));
        assert!(!is_link_folder(FILE_ATTRIBUTE_DIRECTORY.0, 0));
    }

    /// One record of the listing: header (zeros), then the name.
    fn record(layout: &Layout, name: &str, attributes: u32, tag: u32, id: u64, last: bool) -> Vec<u8> {
        let units: Vec<u8> = name.encode_utf16().flat_map(|unit| unit.to_le_bytes()).collect();
        let mut bytes = vec![0u8; layout.header + units.len()];
        bytes[OFFSET_ATTRIBUTES..OFFSET_ATTRIBUTES + 4].copy_from_slice(&attributes.to_le_bytes());
        bytes[OFFSET_NAME_LENGTH..OFFSET_NAME_LENGTH + 4]
            .copy_from_slice(&(units.len() as u32).to_le_bytes());
        bytes[layout.tag..layout.tag + 4].copy_from_slice(&tag.to_le_bytes());
        if let Some(at) = layout.id {
            bytes[at..at + 8].copy_from_slice(&id.to_le_bytes());
        }
        bytes[layout.header..].copy_from_slice(&units);
        while !bytes.len().is_multiple_of(8) {
            bytes.push(0);
        }
        if !last {
            let step = bytes.len() as u32;
            bytes[0..4].copy_from_slice(&step.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn a_listing_buffer_is_parsed_with_ids_and_tags() {
        let dir = FILE_ATTRIBUTE_DIRECTORY.0;
        let mut buffer = record(&LAYOUT_EXTD, ".", dir, 0, 5, false);
        buffer.extend(record(&LAYOUT_EXTD, "Docs", dir, 0, make_frn(40, 2), false));
        buffer.extend(record(&LAYOUT_EXTD, "link", dir | FILE_ATTRIBUTE_REPARSE_POINT.0, 0xA000_0003, 77, false));
        buffer.extend(record(&LAYOUT_EXTD, "a.txt", 0x20, 0, 91, true));
        let mut entries = Vec::new();
        let mut repeats = 0;
        assert_eq!(parse_buffer(&buffer, &LAYOUT_EXTD, &mut entries, &mut repeats), ParseEnd::Done);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["Docs", "link", "a.txt"]);
        assert_eq!(entries[0].id, make_frn(40, 2));
        assert_eq!(entries[1].reparse_tag, 0xA000_0003);
        assert_eq!(entries[2].attributes, 0x20);
    }

    #[test]
    fn a_full_directory_listing_has_no_ids() {
        let buffer = record(&LAYOUT_FULL, "x", 0x10, 0, 0, true);
        let mut entries = Vec::new();
        let mut repeats = 0;
        assert_eq!(parse_buffer(&buffer, &LAYOUT_FULL, &mut entries, &mut repeats), ParseEnd::Done);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, 0);
    }

    #[test]
    fn a_name_that_leaves_the_buffer_stops_the_parse() {
        let mut buffer = record(&LAYOUT_EXTD, "long-name.txt", 0x20, 0, 9, true);
        buffer.truncate(LAYOUT_EXTD.header + 4);
        let mut entries = Vec::new();
        let mut repeats = 0;
        assert_eq!(parse_buffer(&buffer, &LAYOUT_EXTD, &mut entries, &mut repeats), ParseEnd::Stopped);
        assert!(entries.is_empty());
        // A buffer shorter than a header stops too.
        assert_eq!(parse_buffer(&[0u8; 16], &LAYOUT_EXTD, &mut entries, &mut repeats), ParseEnd::Stopped);
    }

    #[test]
    fn a_listing_that_repeats_one_entry_is_stopped() {
        let mut buffer = Vec::new();
        for _ in 0..5 {
            buffer.extend(record(&LAYOUT_EXTD, "same", 0x20, 0, 9, false));
        }
        buffer.extend(record(&LAYOUT_EXTD, "end", 0x20, 0, 10, true));
        let mut entries = Vec::new();
        let mut repeats = 0;
        assert_eq!(parse_buffer(&buffer, &LAYOUT_EXTD, &mut entries, &mut repeats), ParseEnd::Stopped);
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn a_step_that_is_not_aligned_stops_the_parse() {
        let mut buffer = record(&LAYOUT_EXTD, "a", 0x20, 0, 9, false);
        buffer[0..4].copy_from_slice(&13u32.to_le_bytes());
        buffer.extend(vec![0u8; 64]);
        let mut entries = Vec::new();
        let mut repeats = 0;
        assert_eq!(parse_buffer(&buffer, &LAYOUT_EXTD, &mut entries, &mut repeats), ParseEnd::Stopped);
    }

    // --- real folders below target/tmp ---

    const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";

    /// Makes files (a name that ends with `\` is a folder) in a fresh folder.
    fn tree(label: &str, entries: &[(&str, &str)]) -> std::path::PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../target/tmp/prism-walk-test-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = std::path::PathBuf::from(display_root(&root.canonicalize().unwrap()));
        for (name, text) in entries {
            let path = root.join(name);
            if name.ends_with('\\') {
                std::fs::create_dir_all(path).unwrap();
            } else {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
        }
        root
    }

    fn project() -> std::path::PathBuf {
        tree(
            "project",
            &[
                (r"app\Cargo.toml", ""),
                (r"app\src\main.rs", ""),
                (r"app\target\debug\app.exe", ""),
                (r"notes\target\plan.txt", ""),
                (r"tool\CACHEDIR.TAG", TAG),
                (r"tool\blob\x.bin", ""),
                (r"notes\CACHEDIR.TAG", "how these files work, in more than forty letters"),
                (r"web\node_modules\pkg\index.js", ""),
                (r"web\page.html", ""),
                (r"empty\", ""),
            ],
        )
    }

    fn project_rules() -> Exclusions {
        Exclusions::with_home(&["node_modules", "<cachedir.tag>", "target <beside> cargo.toml"], None)
    }

    /// The nodes as sorted paths below the root. `!` marks an excluded folder.
    fn paths(root_record: u64, nodes: &[FsNode]) -> Vec<String> {
        let by_record: std::collections::HashMap<u64, &FsNode> =
            nodes.iter().map(|node| (node.record, node)).collect();
        assert_eq!(by_record.len(), nodes.len(), "each entry is sent once");
        let mut paths: Vec<String> = nodes
            .iter()
            .map(|node| {
                let mut path = node.name.clone();
                let mut above = node.parent_record;
                while above != root_record {
                    let parent = by_record[&above];
                    assert!(!parent.excluded, "{path} is in an excluded folder");
                    path = format!("{}\\{path}", parent.name);
                    above = parent.parent_record;
                }
                if node.excluded { format!("{path}!") } else { path }
            })
            .collect();
        paths.sort();
        paths
    }

    const PROJECT: [&str; 14] = [
        "app",
        r"app\Cargo.toml",
        r"app\src",
        r"app\src\main.rs",
        r"app\target!",
        "empty",
        "notes",
        r"notes\CACHEDIR.TAG",
        r"notes\target",
        r"notes\target\plan.txt",
        "tool!",
        "web",
        r"web\node_modules!",
        r"web\page.html",
    ];

    fn walk_all(root: &Path, synthetic: bool, threads: usize) -> (Vec<FsNode>, u64) {
        let (digest, cancel) = (AtomicU64::new(0), AtomicBool::new(false));
        let options = WalkOptions { threads, background_throttle: false, synthetic };
        let (sender, receiver) = sync_channel(1024);
        walk_volume_to_sender(root, &project_rules(), &cancel, options, sender, None, &digest).expect("walk");
        (receiver.into_iter().flatten().collect(), digest.into_inner())
    }

    #[test]
    fn a_walk_enters_no_excluded_folder_and_names_each_once() {
        let root = project();
        for threads in [1, 4] {
            let (nodes, _) = walk_all(&root, false, threads);
            assert_eq!(paths(root_record(&root).unwrap(), &nodes), PROJECT);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_walk_of_a_cargo_project_finds_the_program() {
        let cargo_tag = format!("{TAG}# This file is a cache directory tag created by cargo.\n");
        let root = tree(
            "cargo",
            &[
                (r"app\Cargo.toml", ""),
                (r"app\target\CACHEDIR.TAG", &cargo_tag),
                (r"app\target\release\.cargo-lock", ""),
                (r"app\target\release\deps\app-1a2b.o", ""),
                (r"app\target\release\build\serde\5041\out\gen.rs", ""),
                (r"app\target\release\app.exe", ""),
                (r"home\registry\CACHEDIR.TAG", &cargo_tag),
                (r"home\registry\src\serde\lib.rs", ""),
            ],
        );
        let (rules, cancel, mut nodes) =
            (Exclusions::default_list(Path::new(r"C:\data")), AtomicBool::new(false), Vec::new());
        walk_volume_options(&root, &rules, &cancel, WalkOptions::default(), &mut |node| nodes.push(node)).unwrap();
        assert_eq!(
            paths(root_record(&root).unwrap(), &nodes),
            [
                "app",
                r"app\Cargo.toml",
                r"app\target",
                r"app\target\CACHEDIR.TAG",
                r"app\target\release",
                r"app\target\release\.cargo-lock",
                r"app\target\release\app.exe",
                r"app\target\release\build!",
                r"app\target\release\deps!",
                "home",
                r"home\registry!",
            ]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_digest_of_a_walk_without_ids_tells_a_changed_tree() {
        let root = tree("digest", &[(r"a\x.txt", ""), (r"b\y.txt", ""), (r"b\c\z.txt", "")]);
        let (nodes, first) = walk_all(&root, true, 1);
        assert_eq!(paths(0, &nodes).len(), 6);
        assert_eq!(walk_all(&root, true, 4).1, first, "the order of the threads does not count");
        std::fs::write(root.join(r"a\x.txt"), "other bytes").unwrap();
        assert_eq!(walk_all(&root, true, 1).1, first, "only names count");
        std::fs::rename(root.join(r"a\x.txt"), root.join(r"b\x.txt")).unwrap();
        assert_ne!(walk_all(&root, true, 1).1, first, "the same names in other folders");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_folder_reader_walks_and_lists_the_folder_it_is_asked_for() {
        let root = tree(
            "reader",
            &[(r"new\sub\deep.txt", ""), (r"new\top.txt", ""), (r"tagged\CACHEDIR.TAG", TAG), (r"tagged\x", "")],
        );
        let (rules, cancel) = (project_rules(), AtomicBool::new(false));
        let folder = |name: &str| {
            let (record, seq) = split_frn(folder_id(&root.join(name)).unwrap());
            let parent_record = root_record(&root).unwrap();
            FsNode { record, seq, parent_record, name: name.into(), is_dir: true, excluded: false, link: false }
        };
        let path = |name: &str| root.join(name).to_string_lossy().into_owned();
        let mut reader = FolderReader::default();
        let mut nodes = Vec::new();
        let new = folder("new");
        assert!(reader.walk(&path("new"), &new, &rules, &cancel, &mut nodes));
        assert_eq!(nodes[0], new, "the folder comes first");
        let expected = ["new", r"new\sub", r"new\sub\deep.txt", r"new\top.txt"];
        assert_eq!(paths(new.parent_record, &nodes), expected);

        nodes.clear();
        assert!(reader.walk(&path("tagged"), &folder("tagged"), &rules, &cancel, &mut nodes));
        assert_eq!(nodes, [FsNode { excluded: true, ..folder("tagged") }]);

        // Another folder is at the path now, or none.
        nodes.clear();
        assert!(reader.walk(&path("tagged"), &new, &rules, &cancel, &mut nodes));
        assert!(reader.walk(&path("gone"), &new, &rules, &cancel, &mut nodes));
        assert!(nodes.is_empty());
        assert!(reader.list(&path("new"), folder("tagged").record, 10).is_empty());
        let mut names: Vec<_> =
            reader.list(&path("new"), new.record, 10).into_iter().map(|node| (node.name, node.is_dir)).collect();
        names.sort();
        assert_eq!(names, [("sub".to_string(), true), ("top.txt".to_string(), false)]);

        cancel.store(true, Ordering::Relaxed);
        assert!(!reader.walk(&path("new"), &new, &rules, &cancel, &mut nodes));
        let _ = std::fs::remove_dir_all(root);
    }
}
