//! The volumes of the PC, and what a volume thread waits for: a change of a
//! name on its volume, or the signal to stop.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindFirstVolumeW,
    FindNextChangeNotification, FindNextVolumeW, FindVolumeClose, GetDriveTypeW, GetLogicalDrives,
    GetLogicalDriveStringsW, GetVolumeInformationW, GetVolumeNameForVolumeMountPointW,
    GetVolumePathNamesForVolumeNameW, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
};
use windows::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::System::WindowsProgramming::{
    DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
};

use crate::win32::wide;
use super::types::VolumeInfo;

const GUID_PREFIX: &str = r"\\?\Volume{";

// ---------------------------------------------------------------------------
// Waiting
// ---------------------------------------------------------------------------

/// A signal that ends a sleep. Once set, it stays set.
pub struct StopSignal(HANDLE);

// SAFETY: an event handle can be used from any thread.
unsafe impl Send for StopSignal {}
unsafe impl Sync for StopSignal {}

impl Default for StopSignal {
    fn default() -> Self {
        // SAFETY: no pointer goes in. It fails only when the process has no
        // handles left; then sleeps end at their full time.
        Self(unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.unwrap_or_default())
    }
}

impl StopSignal {
    pub fn set(&self) {
        // SAFETY: the handle lives as long as `self`.
        let _ = unsafe { SetEvent(self.0) };
    }

    /// Waits for `limit`, or until the signal is set.
    pub fn sleep(&self, limit: Duration) {
        // SAFETY: the handle lives as long as `self`.
        if unsafe { WaitForSingleObject(self.0, milliseconds(limit)) } == WAIT_FAILED {
            std::thread::sleep(limit);
        }
    }
}

impl Drop for StopSignal {
    fn drop(&mut self) {
        // SAFETY: the handle was made in `default` and is closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn milliseconds(time: Duration) -> u32 {
    u32::try_from(time.as_millis()).unwrap_or(u32::MAX - 1)
}

/// How a wait for a change ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wake {
    Changed,
    /// The time is over, or the stop signal is set.
    Quiet,
    /// This watch says nothing any more.
    Broken,
}

/// Tells that a name changed somewhere in a folder tree: a create, a delete, a
/// rename, or a hard link. Waiting for it costs nothing while nothing happens.
pub struct NameWatch(HANDLE);

// SAFETY: a change notification handle can be used from any thread.
unsafe impl Send for NameWatch {}

impl NameWatch {
    /// Starts to watch. `None` when the volume cannot do it.
    pub fn open(root: &Path) -> Option<Self> {
        let text = root.to_string_lossy();
        let root = wide(&format!("{}\\", text.trim_end_matches(['\\', '/'])));
        let names = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME;
        // SAFETY: `root` is NUL-terminated and outlives the call.
        let handle = unsafe { FindFirstChangeNotificationW(PCWSTR(root.as_ptr()), true, names) };
        handle.ok().map(Self)
    }

    /// Waits for a change since the last wait that said `Changed`.
    pub fn wait(&self, stop: &StopSignal, limit: Duration) -> Wake {
        // SAFETY: both handles live as long as the borrows.
        let woken = unsafe { WaitForMultipleObjects(&[stop.0, self.0], false, milliseconds(limit)) };
        if woken == WAIT_TIMEOUT || woken == WAIT_OBJECT_0 {
            return Wake::Quiet;
        }
        // From here on the next change is kept until the next wait, so the
        // caller can look for the changes now and loses none.
        // SAFETY: the handle lives as long as `self`.
        if woken.0 == WAIT_OBJECT_0.0 + 1 && unsafe { FindNextChangeNotification(self.0) }.is_ok() {
            Wake::Changed
        } else {
            Wake::Broken
        }
    }
}

impl Drop for NameWatch {
    fn drop(&mut self) {
        // SAFETY: the handle was opened in `open` and is closed once.
        let _ = unsafe { FindCloseChangeNotification(self.0) };
    }
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

/// With only fixed drives, and the same drive letters as before, the volumes
/// are looked up this often: a drive can be unlocked, or mounted in a folder.
const FIXED_INTERVAL: Duration = Duration::from_secs(2 * 60);
/// A lookup may take this share of the time. An unplugged network drive can
/// block it for seconds.
const LOOKUP_SHARE: u32 = 50;

/// Looks up the volumes when they can have changed.
#[derive(Default)]
pub struct Discovery {
    letters: u32,
    /// Full lookups to do, whatever the letters say.
    owed: u32,
    last: Option<(Instant, Duration)>,
}

impl Discovery {
    /// The volumes, or `None` when a lookup is not due. After a change of the
    /// drive letters it looks `passes` more times: a volume that is gone counts
    /// as gone only after a few lookups.
    pub fn look(&mut self, passes: u32) -> Option<Vec<VolumeInfo>> {
        // SAFETY: no arguments.
        let letters = unsafe { GetLogicalDrives() };
        if letters != self.letters {
            self.letters = letters;
            self.owed = passes + 1;
        }
        if !self.is_due(has_only_fixed_drives(letters)) {
            return None;
        }
        let started = Instant::now();
        let volumes = discover_volumes();
        self.last = Some((started, started.elapsed()));
        self.owed = self.owed.saturating_sub(1);
        Some(volumes)
    }

    fn is_due(&self, only_fixed: bool) -> bool {
        let Some((started, took)) = self.last else { return true };
        let gap = if only_fixed && self.owed == 0 { FIXED_INTERVAL } else { Duration::ZERO };
        started.elapsed() >= gap.max(took * LOOKUP_SHARE)
    }
}

/// A card reader, a CD drive or a network drive keeps its letter when its
/// volume comes and goes.
fn has_only_fixed_drives(letters: u32) -> bool {
    (0..26u8).filter(|index| letters & (1 << index) != 0).all(|index| {
        let root = wide(&format!("{}:\\", char::from(b'A' + index)));
        // SAFETY: `root` is NUL-terminated and outlives the call.
        unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_FIXED }
    })
}

pub fn discover_volumes() -> Vec<VolumeInfo> {
    let mut records = Vec::new();

    for volume_guid_path in enumerate_volume_guids() {
        if let Some(volume) = inspect_guid_volume(&volume_guid_path, "volume-guid", None) {
            records.push(volume);
        }
    }

    // Logical drives are a safety net for mounts omitted by GUID enumeration
    // and for mapped or unusual drives that cannot resolve to a volume GUID.
    for root in get_logical_drives() {
        match volume_name_for_mount_point(&root) {
            Ok(volume_guid_path) => {
                if let Some(volume) =
                    inspect_guid_volume(&volume_guid_path, "logical-drive", Some(root.clone()))
                {
                    records.push(volume);
                }
            }
            Err(error) => {
                debug_api_error(
                    "GetVolumeNameForVolumeMountPointW",
                    &root.to_string_lossy(),
                    &error,
                );
                if let Some(volume) = inspect_logical_fallback(&root) {
                    records.push(volume);
                }
            }
        }
    }

    let volumes = merge_volume_records(records);
    if super::catalog_debug_enabled() {
        for volume in &volumes {
            eprintln!(
                "{}",
                serde_json::json!({
                    "event": "volume_discovered",
                    "sources": volume.discovery_sources,
                    "raw_volume_guid_path": volume.volume_guid_path,
                    "volume_id": volume.volume_id,
                    "mount_paths": volume.mount_paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
                    "canonical_mount_path": volume.canonical_mount_path().map(|p| p.to_string_lossy().into_owned()),
                    "drive_letter": volume.drive_letter,
                    "drive_type": volume.drive_type,
                    "file_system": volume.fs_type,
                    "label": volume.label,
                    "accessible": volume.accessible,
                })
            );
        }
    }
    volumes
}

impl VolumeInfo {
    pub fn normalized_mount_paths(&self) -> Vec<PathBuf> {
        normalize_mount_paths(&self.mount_paths)
    }

    pub fn canonical_mount_path(&self) -> Option<PathBuf> {
        canonical_mount_path_with(&self.mount_paths, |path| path.try_exists().unwrap_or(false))
    }

    pub fn recompute_mount_metadata(&mut self) {
        self.mount_paths = self.normalized_mount_paths();
        self.drive_letter = self
            .canonical_mount_path()
            .as_deref()
            .and_then(drive_letter_from_mount_path)
            .or_else(|| {
                self.mount_paths
                    .iter()
                    .find_map(|path| drive_letter_from_mount_path(path))
            });
        self.accessible = self
            .canonical_mount_path()
            .is_some_and(|path| path.try_exists().unwrap_or(false));
    }
}

pub fn drive_letter_from_mount_path(path: &Path) -> Option<String> {
    let value = path.as_os_str().to_string_lossy();
    let bytes = value.as_bytes();
    if bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        Some(format!("{}:", (bytes[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

pub fn canonical_mount_path_with(
    paths: &[PathBuf],
    accessible: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let mut paths = normalize_mount_paths(paths);
    paths.sort_by(|left, right| {
        let left_accessible = accessible(left);
        let right_accessible = accessible(right);
        let left_drive = drive_letter_from_mount_path(left).is_some();
        let right_drive = drive_letter_from_mount_path(right).is_some();
        (
            !left_accessible,
            !left_drive,
            component_count(left),
            mount_key(left),
        )
            .cmp(&(
                !right_accessible,
                !right_drive,
                component_count(right),
                mount_key(right),
            ))
    });
    paths.into_iter().next()
}

pub fn merge_volume_records(records: Vec<VolumeInfo>) -> Vec<VolumeInfo> {
    let mut merged: Vec<VolumeInfo> = Vec::new();
    for mut incoming in records {
        incoming.recompute_mount_metadata();
        let position = merged
            .iter()
            .position(|existing| records_represent_same_volume(existing, &incoming));
        if let Some(position) = position {
            merge_into(&mut merged[position], incoming);
        } else {
            merged.push(incoming);
        }
    }
    for volume in &mut merged {
        volume.recompute_mount_metadata();
    }
    merged.sort_by_key(|volume| {
        volume
            .canonical_mount_path()
            .as_deref()
            .map(mount_key)
            .unwrap_or_else(|| volume.volume_id.to_lowercase())
    });
    merged
}

fn records_represent_same_volume(left: &VolumeInfo, right: &VolumeInfo) -> bool {
    if left.volume_id.eq_ignore_ascii_case(&right.volume_id) {
        return true;
    }
    if let (Some(left_guid), Some(right_guid)) = (&left.volume_guid_path, &right.volume_guid_path) {
        if left_guid.eq_ignore_ascii_case(right_guid) {
            return true;
        }
    }
    let left_aliases: HashSet<String> = left.mount_paths.iter().map(|p| mount_key(p)).collect();
    right.mount_paths.iter().any(|path| {
        left_aliases.contains(&mount_key(path))
            && left.drive_type == right.drive_type
            && (left.fs_type.is_empty()
                || right.fs_type.is_empty()
                || left.fs_type.eq_ignore_ascii_case(&right.fs_type))
    })
}

fn merge_into(existing: &mut VolumeInfo, incoming: VolumeInfo) {
    existing.mount_paths.extend(incoming.mount_paths);
    existing
        .discovery_sources
        .extend(incoming.discovery_sources);
    existing.discovery_sources.sort();
    existing.discovery_sources.dedup();
    if existing.volume_guid_path.is_none() {
        existing.volume_guid_path = incoming.volume_guid_path;
        existing.volume_id = incoming.volume_id;
    }
    if existing.label.is_empty() {
        existing.label = incoming.label;
    }
    if existing.fs_type.is_empty() {
        existing.fs_type = incoming.fs_type;
    }
    if existing.drive_type == 0 {
        existing.drive_type = incoming.drive_type;
    }
    existing.accessible |= incoming.accessible;
    existing.recompute_mount_metadata();
}

fn inspect_guid_volume(
    volume_guid_path: &str,
    source: &str,
    logical_alias: Option<PathBuf>,
) -> Option<VolumeInfo> {
    let mut mount_paths = match get_volume_mount_paths(volume_guid_path) {
        Ok(paths) => paths,
        Err(error) => {
            debug_api_error("GetVolumePathNamesForVolumeNameW", volume_guid_path, &error);
            Vec::new()
        }
    };
    if let Some(alias) = logical_alias {
        mount_paths.push(alias);
    }
    let mount_paths = normalize_mount_paths(&mount_paths);
    let canonical =
        canonical_mount_path_with(&mount_paths, |path| path.try_exists().unwrap_or(false))?;
    let (drive_type, label, fs_type) = inspect_mount_metadata(&canonical)?;
    let mut volume = VolumeInfo {
        volume_id: stable_guid_id(volume_guid_path)?,
        volume_guid_path: Some(volume_guid_path.to_string()),
        discovery_sources: vec![source.to_string()],
        drive_letter: None,
        mount_paths,
        drive_type,
        label,
        fs_type,
        accessible: canonical.try_exists().unwrap_or(false),
    };
    volume.recompute_mount_metadata();
    Some(volume)
}

fn inspect_logical_fallback(root: &Path) -> Option<VolumeInfo> {
    let (drive_type, label, fs_type) = inspect_mount_metadata(root)?;
    let mut serial_number = 0u32;
    let wide_root = wide(root.as_os_str().to_string_lossy().as_ref());
    let mut max_component_len = 0u32;
    let mut flags = 0u32;
    let _ = unsafe {
        GetVolumeInformationW(
            PCWSTR(wide_root.as_ptr()),
            None,
            Some(&mut serial_number),
            Some(&mut max_component_len),
            Some(&mut flags),
            None,
        )
    };
    let drive_letter = drive_letter_from_mount_path(root);
    let volume_id = if serial_number != 0 {
        format!("vol_{serial_number:08x}")
    } else if let Some(letter) = &drive_letter {
        format!("drive_{}", letter.to_ascii_lowercase())
    } else {
        format!(
            "path_{}",
            mount_key(root).replace(['\\', '/', ':', '?'], "_")
        )
    };
    let mut volume = VolumeInfo {
        volume_id,
        volume_guid_path: None,
        discovery_sources: vec!["logical-drive-fallback".to_string()],
        drive_letter,
        mount_paths: vec![root.to_path_buf()],
        drive_type,
        label,
        fs_type,
        accessible: root.try_exists().unwrap_or(false),
    };
    volume.recompute_mount_metadata();
    Some(volume)
}

fn inspect_mount_metadata(root: &Path) -> Option<(u32, String, String)> {
    // GetDriveTypeW and GetVolumeInformationW require a root path ending in a
    // separator, including mounted-folder roots.
    let root_text = root.as_os_str().to_string_lossy();
    let api_root = if root_text.ends_with(['\\', '/']) {
        root_text.into_owned()
    } else {
        format!("{root_text}\\")
    };
    let wide_root = wide(&api_root);
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(wide_root.as_ptr())) };
    if !is_supported_drive_type(drive_type) {
        return None;
    }
    let mut volume_name_buf = [0u16; 260];
    let mut serial_number = 0u32;
    let mut max_component_len = 0u32;
    let mut flags = 0u32;
    let mut fs_name_buf = [0u16; 260];
    let result = unsafe {
        GetVolumeInformationW(
            PCWSTR(wide_root.as_ptr()),
            Some(&mut volume_name_buf),
            Some(&mut serial_number),
            Some(&mut max_component_len),
            Some(&mut flags),
            Some(&mut fs_name_buf),
        )
    };
    if let Err(error) = result {
        debug_api_error("GetVolumeInformationW", &root.to_string_lossy(), &error);
        if drive_type == DRIVE_CDROM {
            return None;
        }
    }
    Some((
        drive_type,
        wide_to_string(&volume_name_buf),
        wide_to_string(&fs_name_buf),
    ))
}

fn enumerate_volume_guids() -> Vec<String> {
    let mut output = Vec::new();
    let mut buffer = [0u16; 512];
    let handle = match unsafe { FindFirstVolumeW(&mut buffer) } {
        Ok(handle) => handle,
        Err(error) => {
            debug_api_error("FindFirstVolumeW", "", &error);
            return output;
        }
    };
    loop {
        let volume_guid = wide_to_string(&buffer);
        if !volume_guid.is_empty() {
            output.push(volume_guid);
        }
        if let Err(error) = unsafe { FindNextVolumeW(handle, &mut buffer) } {
            // ERROR_NO_MORE_FILES is the expected enumeration terminator, but
            // retaining the code in debug output makes partial discovery clear.
            debug_api_error("FindNextVolumeW", "", &error);
            break;
        }
    }
    let _ = unsafe { FindVolumeClose(handle) };
    output
}

fn volume_name_for_mount_point(root: &Path) -> Result<String, windows::core::Error> {
    let wide_root = wide(root.as_os_str().to_string_lossy().as_ref());
    let mut buffer = [0u16; 512];
    unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(wide_root.as_ptr()), &mut buffer) }?;
    Ok(wide_to_string(&buffer))
}

fn get_volume_mount_paths(volume_guid: &str) -> Result<Vec<PathBuf>, windows::core::Error> {
    let wide_volume = wide(volume_guid);
    let mut required = 0u32;
    let first = unsafe {
        GetVolumePathNamesForVolumeNameW(PCWSTR(wide_volume.as_ptr()), None, &mut required)
    };
    if required == 0 {
        first?;
        return Ok(Vec::new());
    }
    let mut buffer = vec![0u16; required as usize];
    unsafe {
        GetVolumePathNamesForVolumeNameW(
            PCWSTR(wide_volume.as_ptr()),
            Some(&mut buffer),
            &mut required,
        )
    }?;
    Ok(buffer
        .split(|unit| *unit == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| PathBuf::from(OsString::from_wide(slice)))
        .collect())
}

fn get_logical_drives() -> Vec<PathBuf> {
    let required = unsafe { GetLogicalDriveStringsW(None) };
    if required == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u16; required as usize + 1];
    let written = unsafe { GetLogicalDriveStringsW(Some(&mut buffer)) } as usize;
    if written == 0 || written > buffer.len() {
        return Vec::new();
    }
    buffer[..written]
        .split(|unit| *unit == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| PathBuf::from(OsString::from_wide(slice)))
        .collect()
}

fn normalize_mount_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::new();
    for path in paths {
        let path = normalize_mount_path(path);
        if seen.insert(mount_key(&path)) {
            normalized.push(path);
        }
    }
    normalized.sort_by_key(|path| mount_key(path));
    normalized
}

fn normalize_mount_path(path: &Path) -> PathBuf {
    let value = path.as_os_str().to_string_lossy().replace('/', "\\");
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let letter = (bytes[0] as char).to_ascii_uppercase();
        let suffix = value[2..].trim_end_matches('\\');
        if suffix.is_empty() {
            return PathBuf::from(format!("{letter}:\\"));
        }
        return PathBuf::from(format!("{letter}:{suffix}"));
    }
    if value.starts_with(r"\\") {
        return PathBuf::from(value.trim_end_matches('\\'));
    }
    PathBuf::from(value.trim_end_matches('\\'))
}

fn stable_guid_id(volume_guid_path: &str) -> Option<String> {
    let lower = volume_guid_path.to_ascii_lowercase();
    lower
        .strip_prefix(&GUID_PREFIX.to_ascii_lowercase())
        .and_then(|value| value.strip_suffix("}\\"))
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn component_count(path: &Path) -> usize {
    path.components().count()
}

fn mount_key(path: &Path) -> String {
    path.as_os_str().to_string_lossy().to_lowercase()
}

fn is_supported_drive_type(drive_type: u32) -> bool {
    matches!(
        drive_type,
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK | DRIVE_REMOTE | DRIVE_CDROM
    )
}

fn wide_to_string(wide: &[u16]) -> String {
    let end = wide
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(wide.len());
    OsString::from_wide(&wide[..end])
        .to_string_lossy()
        .into_owned()
}

fn debug_api_error(api: &str, input: &str, error: &windows::core::Error) {
    if super::catalog_debug_enabled() {
        eprintln!(
            "{}",
            serde_json::json!({
                "event": "volume_api_error",
                "api": api,
                "input": input,
                "error": error.to_string(),
                "hresult": format!("0x{:08x}", error.code().0 as u32),
            })
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_watch_wakes_for_a_new_name_and_sleeps_without_one() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../target/tmp/prism-watch-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("deep")).unwrap();
        let watch = NameWatch::open(&dir).expect("a watch");
        let stop = StopSignal::default();
        let short = Duration::from_millis(30);
        assert_eq!(watch.wait(&stop, short), Wake::Quiet);
        // A change below a subfolder, also when nobody waits at that moment.
        std::fs::write(dir.join(r"deep\new.txt"), "x").unwrap();
        assert_eq!(watch.wait(&stop, Duration::from_secs(10)), Wake::Changed);
        while watch.wait(&stop, short) == Wake::Changed {}
        // The bytes of a file are no name.
        std::fs::write(dir.join(r"deep\new.txt"), "other bytes").unwrap();
        assert_eq!(watch.wait(&stop, short), Wake::Quiet);
        std::fs::rename(dir.join(r"deep\new.txt"), dir.join("moved.txt")).unwrap();
        assert_eq!(watch.wait(&stop, Duration::from_secs(10)), Wake::Changed);
        // A stop ends a long wait.
        stop.set();
        let started = Instant::now();
        while watch.wait(&stop, Duration::from_secs(60)) == Wake::Changed {}
        stop.sleep(Duration::from_secs(60));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(NameWatch::open(&dir.join("missing")).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lookup_of_volumes_waits_until_one_can_have_changed() {
        let ago = |seconds: u64| Instant::now().checked_sub(Duration::from_secs(seconds)).expect("uptime");
        let after = |seconds, took_ms, owed| Discovery {
            letters: 4,
            owed,
            last: Some((ago(seconds), Duration::from_millis(took_ms))),
        };
        assert!(Discovery::default().is_due(true));
        assert!(!after(60, 5, 0).is_due(true), "fixed drives, the same letters");
        assert!(after(60, 5, 1).is_due(true), "a volume can be gone");
        assert!(after(60, 5, 0).is_due(false), "a card reader");
        assert!(after(130, 5, 0).is_due(true));
        assert!(!after(60, 5_000, 1).is_due(false), "a network drive that blocks for seconds");
    }
}
