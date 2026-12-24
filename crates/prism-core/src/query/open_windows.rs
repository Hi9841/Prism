//! Visible top-level windows for Phase 1 (EnumWindows). Kept in-process.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::BOOL;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetLastActivePopup, GetWindowLongW,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, SetForegroundWindow, ShowWindow, GA_ROOTOWNER, GWL_EXSTYLE, SW_RESTORE,
    WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};

use super::score::{MatchClass, Query, WORD_MATCH};

const SKIP_CLASSES: &[&str] = &[
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Progman",
    "WorkerW",
    "Windows.Internal.Shell.TabProxyWindow",
    "IME",
    "MSCTFIME UI",
];

#[derive(Clone, Debug)]
pub struct OpenWindow {
    pub hwnd: i64,
    pub title: String,
    pub process_name: String,
}

/// How long the keys of one word share a list: it takes 0.1 ms and more for
/// each open window, and the user who types opens none.
const LIST_FRESH: Duration = Duration::from_secs(1);

/// The open windows, at most `LIST_FRESH` old.
pub fn recent() -> Arc<Vec<OpenWindow>> {
    static LAST: Mutex<Option<(Instant, Arc<Vec<OpenWindow>>)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some((_, windows)) = last.as_ref().filter(|(at, _)| at.elapsed() < LIST_FRESH) {
        return windows.clone();
    }
    let windows = Arc::new(list());
    *last = Some((Instant::now(), windows.clone()));
    windows
}

pub fn list() -> Vec<OpenWindow> {
    let mut windows = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(collect_window),
            LPARAM((&mut windows as *mut Vec<OpenWindow>) as isize),
        );
    }
    windows
}

pub fn search<'a>(
    query: &Query,
    windows: &'a [OpenWindow],
    limit: usize,
) -> Vec<(&'a OpenWindow, i32)> {
    let mut ranked: Vec<(&OpenWindow, i32)> =
        windows.iter().filter_map(|window| Some((window, window_score(query, window)?))).collect();
    ranked.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.title.to_lowercase().cmp(&b.0.title.to_lowercase()))
    });
    ranked.truncate(limit);
    ranked
}

/// A window is the whole answer when the query names its app: the program, or
/// the last part of the title ("mod.rs - prism - Visual Studio Code"). The rest
/// of a title is free text, so only literal word starts count there, as in a
/// keyword.
fn window_score(query: &Query, window: &OpenWindow) -> Option<i32> {
    let program = window.process_name.rsplit_once('.').map_or(window.process_name.as_str(), |(stem, _)| stem);
    let app = window.title.rsplit(" - ").next().unwrap_or_default();
    let named = |text: &str| query.score(text).filter(|score| MatchClass::of(*score) >= MatchClass::Start);
    named(program).max(named(app)).max(query.keyword_score(&window.title).map(|score| score.max(WORD_MATCH)))
}

pub fn focus(hwnd_value: i64) -> Result<(), String> {
    if hwnd_value == 0 {
        return Err("invalid window handle".to_string());
    }
    let hwnd = HWND(hwnd_value as *mut std::ffi::c_void);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return Err("that window is no longer open".to_string());
        }
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        // The palette calls this while it still holds the foreground, then
        // hides. SetForegroundWindow's return value is the result. A
        // same-process PID match would accept a different window of that
        // app, and SetActiveWindow/SetFocus on a foreign HWND clear this
        // thread's active window. Flashing HWND_TOPMOST can leave the target
        // stuck above every other window.
        if SetForegroundWindow(hwnd).as_bool() {
            return Ok(());
        }
        // A minimized window often denies the first call until restore finishes.
        std::thread::sleep(std::time::Duration::from_millis(40));
        if SetForegroundWindow(hwnd).as_bool() {
            return Ok(());
        }
        Err("Windows did not switch to that window".to_string())
    }
}

unsafe extern "system" fn collect_window(hwnd: HWND, detail: LPARAM) -> BOOL {
    let windows = unsafe { &mut *(detail.0 as *mut Vec<OpenWindow>) };
    if windows.len() >= 64 {
        return BOOL(0);
    }
    if let Some(window) = describe(hwnd) {
        windows.push(window);
        if windows.len() >= 64 {
            return BOOL(0);
        }
    }
    BOOL(1)
}

fn describe(hwnd: HWND) -> Option<OpenWindow> {
    unsafe {
        if hwnd.0.is_null() || !IsWindowVisible(hwnd).as_bool() || crate::taskbar::cloaked(hwnd) {
            return None;
        }
        if !is_switch_target(hwnd) {
            return None;
        }
        let class_name = window_class(hwnd);
        if SKIP_CLASSES
            .iter()
            .any(|skip| class_name.eq_ignore_ascii_case(skip))
        {
            return None;
        }
        let title = window_title(hwnd);
        if title.is_empty() {
            return None;
        }
        let mut process_id = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut process_id));
        if process_id == 0 || process_id == GetCurrentProcessId() {
            return None;
        }
        Some(OpenWindow {
            hwnd: hwnd.0 as i64,
            title,
            process_name: process_stem(process_id).unwrap_or_default(),
        })
    }
}

fn is_switch_target(hwnd: HWND) -> bool {
    unsafe {
        let owner = GetAncestor(hwnd, GA_ROOTOWNER);
        let mut walk = if owner.0.is_null() { hwnd } else { owner };
        for _ in 0..8 {
            let popup = GetLastActivePopup(walk);
            if popup.0.is_null() || popup == walk || IsWindowVisible(popup).as_bool() {
                if !popup.0.is_null() {
                    walk = popup;
                }
                break;
            }
            walk = popup;
        }
        if walk != hwnd {
            return false;
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let tool = ex & WS_EX_TOOLWINDOW.0 != 0;
        let app = ex & WS_EX_APPWINDOW.0 != 0;
        !tool || app
    }
}

fn window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buffer = vec![0u16; len as usize + 1];
        let written = GetWindowTextW(hwnd, &mut buffer);
        if written <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buffer[..written as usize])
    }
}

fn window_class(hwnd: HWND) -> String {
    unsafe {
        let mut buffer = [0u16; 256];
        let len = GetClassNameW(hwnd, &mut buffer);
        if len <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buffer[..len as usize])
    }
}

fn process_stem(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buffer = [0u16; 1024];
        let mut size = buffer.len() as u32;
        let success = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buffer.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(handle);
        if success.is_err() || size == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buffer[..size as usize]);
        std::path::Path::new(&path)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    }
}
