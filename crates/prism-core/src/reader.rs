//! Reads the apps, the Windows tools and the settings of Windows in a process
//! of its own.
//!
//! The shell loads its code and its caches into the process that asks it, and
//! runs the icon handlers of other programs there: 22 MB that a process keeps
//! until it ends. Prism runs for weeks and reads seldom, so a child process
//! reads, writes the lists into the data folder, and ends. A handler that
//! hangs or crashes takes only the child down.
//!
//! The child has the name of the app, and the installer looks for the app by
//! that name. So it must not outlive Prism: Windows ends it with Prism (a job
//! object), and it also watches Prism itself. It ends before the
//! single-instance check, which never sees it.

use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows::Win32::System::Threading::{
    OpenProcess, WaitForSingleObject, BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW, INFINITE, PROCESS_SYNCHRONIZE,
};

/// `prism.exe --read-windows <data folder> <list> <process id of Prism>`.
const ARGUMENT: &str = "--read-windows";
/// The first scan of a PC took 12 s. A child that needs this long hangs.
const TIMEOUT_MS: u32 = 5 * 60 * 1000;

/// A list that comes from Windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum List {
    /// The apps, with what the last scan found out about unchanged files.
    Apps,
    /// The apps, all read again.
    AllApps,
    Tools,
    Settings,
}

impl List {
    pub const ALL: [Self; 4] = [Self::Apps, Self::AllApps, Self::Tools, Self::Settings];

    pub fn name(self) -> &'static str {
        match self {
            Self::Apps => "apps",
            Self::AllApps => "all-apps",
            Self::Tools => "tools",
            Self::Settings => "settings",
        }
    }

    /// Reads the list into its file in `folder`, in this process.
    fn write(self, folder: &Path) -> Result<(), String> {
        let apps = crate::backend::apps_file(folder);
        match self {
            Self::Apps => crate::apps::rescan(&apps).map(|_| ()),
            Self::AllApps => crate::apps::scan_force(&apps).map(|_| ()),
            Self::Tools => crate::windows_tools::STORE.save(folder),
            Self::Settings => crate::settings_index::STORE.save(folder),
        }
    }
}

static IN_CHILD_PROCESS: AtomicBool = AtomicBool::new(false);

/// From now on [`read`] starts this executable again. Only an executable whose
/// `main` calls [`run_if_requested`] may ask for it.
pub fn use_child_process() {
    IN_CHILD_PROCESS.store(true, Ordering::Release);
}

/// Reads one list and returns true when this process was started as a reader.
pub fn run_if_requested() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|mode| mode != ARGUMENT) {
        return false;
    }
    let folder = args.next().map(PathBuf::from);
    let list = args.next().and_then(|name| List::ALL.into_iter().find(|list| name == list.name()));
    if let Some(prism) = args.next().and_then(|id| id.to_str()?.parse().ok()) {
        std::thread::spawn(move || end_after(prism));
    }
    let result = match (folder, list) {
        (Some(folder), Some(list)) => list.write(&folder),
        _ => Err(format!("usage: {ARGUMENT} <data folder> <list>")),
    };
    if let Err(error) = result {
        crate::logs::error("read a list from Windows", &error);
        std::process::exit(1);
    }
    true
}

/// Reads `list` from Windows into its file in `folder`. It takes a second or
/// more: call it off the UI thread. An error means that the child started and
/// failed: a caller that has no list at all reads in this process then.
pub fn read(folder: &Path, list: List) -> Result<(), String> {
    if !IN_CHILD_PROCESS.load(Ordering::Acquire) {
        return list.write(folder);
    }
    match run_child(folder, list) {
        // It hung, or something ended it. This process could end the same way.
        Err(ChildError::Failed(error)) => Err(error),
        // No process: a full memory, a policy, an update that replaces the file.
        Err(ChildError::NotStarted(error)) => {
            crate::logs::error("start the process that reads from Windows", &error);
            list.write(folder)
        }
        Ok(()) => Ok(()),
    }
}

/// Ends this reader when the process that started it is gone.
fn end_after(process_id: u32) {
    if let Ok(process) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, process_id) } {
        unsafe { WaitForSingleObject(process, INFINITE) };
    }
    std::process::exit(1);
}

enum ChildError {
    NotStarted(String),
    Failed(String),
}

fn run_child(folder: &Path, list: List) -> Result<(), ChildError> {
    let executable = std::env::current_exe().map_err(|error| ChildError::NotStarted(error.to_string()))?;
    let mut child = Command::new(executable)
        .arg(ARGUMENT)
        .arg(folder)
        .arg(list.name())
        .arg(std::process::id().to_string())
        .creation_flags(CREATE_NO_WINDOW.0 | BELOW_NORMAL_PRIORITY_CLASS.0)
        .spawn()
        .map_err(|error| ChildError::NotStarted(error.to_string()))?;
    let handle = HANDLE(child.as_raw_handle());
    end_with_this_process(handle);
    if unsafe { WaitForSingleObject(handle, TIMEOUT_MS) } != WAIT_OBJECT_0 {
        let _ = child.kill();
        let _ = child.wait();
        return Err(ChildError::Failed(format!("reading the {} did not end", list.name())));
    }
    match child.wait() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(ChildError::Failed(format!("reading the {} ended with {status}", list.name()))),
        Err(error) => Err(ChildError::Failed(error.to_string())),
    }
}

/// Windows ends the child with Prism: an update must be able to replace the
/// executable once Prism has quit. The lists are written in one step, so an
/// end in the middle leaves the last one.
fn end_with_this_process(child: HANDLE) {
    /// The handle stays open for as long as Prism runs.
    static JOB: OnceLock<Option<isize>> = OnceLock::new();
    let job = *JOB.get_or_init(|| unsafe {
        let job = CreateJobObjectW(None, None).ok()?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = std::mem::size_of_val(&limits) as u32;
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const limits).cast(), size).ok()?;
        Some(job.0 as isize)
    });
    if let Some(job) = job {
        let _ = unsafe { AssignProcessToJobObject(HANDLE(job as *mut _), child) };
    }
}
