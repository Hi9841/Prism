//! Low-level mouse hook to capture taskbar wheel scrolling.
//!
//! Intercepts WM_MOUSEWHEEL events when the cursor is positioned over the
//! Windows taskbar (Shell_TrayWnd or Shell_SecondaryTrayWnd), adjusts the volume
//! of the hovered application (or master volume), shows the OSD HUD, and consumes
//! the wheel message so the taskbar does not scroll horizontally or trigger workspace switching.
//!
//! Windows calls a low-level hook for every movement of the mouse, wherever the
//! pointer is, and waits for it: 13 ms of CPU for each second of movement. The
//! Explorer bridge reports the pointer over the taskbar, so once a report came
//! (the bridge works on this PC) the hook is there only while the pointer is.
//! Without reports (another shortcut than Win, a restarted Explorer) it stays.

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::OnceLock;
use windows::Win32::Foundation::{LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, WindowFromPoint, HHOOK, MSG, MSLLHOOKSTRUCT,
    WH_MOUSE_LL, WM_APP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
};

static HOOK_HANDLE: AtomicIsize = AtomicIsize::new(0);
static HOOK_THREAD_ID: AtomicIsize = AtomicIsize::new(0);
static HOOK_ENABLED: AtomicBool = AtomicBool::new(true);
static AUDIO_ENABLE_GENERATION: AtomicU64 = AtomicU64::new(0);
static AUDIO_REQUESTS: OnceLock<SyncSender<AudioRequest>> = OnceLock::new();

/// The bridge reports the pointer over the taskbar.
static REPORTS: AtomicBool = AtomicBool::new(false);
/// When the pointer was last over a taskbar, and when that was last looked at
/// (`GetTickCount`).
static LAST_OVER: AtomicU32 = AtomicU32::new(0);
static LAST_LOOK: AtomicU32 = AtomicU32::new(0);

/// The hook stays this long after the pointer left the taskbar. Explorer
/// reports at most every 200 ms, so a pointer that comes back later than this
/// is reported at once.
const LINGER_MS: u32 = 1_000;
const LOOK_INTERVAL_MS: u32 = 100;
const AUDIO_QUEUE_CAPACITY: usize = 64;
const MAX_COALESCED_REQUESTS: usize = 16;

#[derive(Clone, Copy, Debug)]
struct AudioRequest {
    point: POINT,
    delta: f32,
    enable_generation: u64,
}

#[derive(Clone, Debug)]
struct ResolvedRequest {
    point: POINT,
    delta: f32,
    enable_generation: u64,
    target: crate::audio::TaskbarTarget,
}

/// Starts the hook, when the user wants it.
pub fn init(enabled: bool) {
    set_enabled(enabled);
}

pub fn set_enabled(enabled: bool) {
    if HOOK_ENABLED.swap(enabled, Ordering::SeqCst) != enabled {
        AUDIO_ENABLE_GENERATION.fetch_add(1, Ordering::SeqCst);
    }
    if enabled {
        start_hook_thread();
    } else {
        stop_hook_thread();
    }
}

/// The bridge saw the pointer over the taskbar: a turn of the wheel can follow.
pub(crate) fn pointer_over_taskbar() {
    REPORTS.store(true, Ordering::SeqCst);
    LAST_OVER.store(unsafe { GetTickCount() }, Ordering::SeqCst);
    if HOOK_ENABLED.load(Ordering::SeqCst) {
        start_hook_thread();
    }
}

pub(crate) fn has_pointer_reports() -> bool {
    REPORTS.load(Ordering::SeqCst)
}

/// The bridge is gone, or Explorer started again without it: the hook must
/// watch for the taskbar itself, until a report comes.
pub(crate) fn pointer_reports_ended() {
    REPORTS.store(false, Ordering::SeqCst);
    if HOOK_ENABLED.load(Ordering::SeqCst) {
        start_hook_thread();
    }
}

fn hook_wanted(enabled: bool, reports: bool, now: u32, last_over: u32) -> bool {
    enabled && (!reports || now.wrapping_sub(last_over) < LINGER_MS)
}

fn hook_wanted_now() -> bool {
    hook_wanted(
        HOOK_ENABLED.load(Ordering::SeqCst),
        REPORTS.load(Ordering::SeqCst),
        unsafe { GetTickCount() },
        LAST_OVER.load(Ordering::SeqCst),
    )
}

/// Ends the hook once the pointer has left the taskbar. A resting pointer sends
/// no events, so a hook that waits for the next movement costs nothing.
unsafe fn look_for_pointer(point: POINT) {
    // Not the time of the event: a program that sends input can write any.
    let now = GetTickCount();
    if !REPORTS.load(Ordering::Relaxed) || now.wrapping_sub(LAST_LOOK.load(Ordering::Relaxed)) < LOOK_INTERVAL_MS {
        return;
    }
    LAST_LOOK.store(now, Ordering::Relaxed);
    if crate::win32::is_taskbar_window(WindowFromPoint(point)) {
        LAST_OVER.store(now, Ordering::SeqCst);
    } else if !hook_wanted_now() && crate::shell_bridge::sees_every_taskbar() {
        stop_hook_thread();
    }
}

fn start_hook_thread() {
    if HOOK_THREAD_ID.compare_exchange(0, -1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    std::thread::spawn(hook_thread_proc);
}

fn stop_hook_thread() {
    let tid = HOOK_THREAD_ID.load(Ordering::SeqCst);
    if tid > 0 {
        unsafe {
            let _ = PostThreadMessageW(tid as u32, WM_APP + 99, WPARAM(0), LPARAM(0));
        }
    }
}

fn start_audio_worker() -> SyncSender<AudioRequest> {
    let (sender, receiver) = sync_channel(AUDIO_QUEUE_CAPACITY);
    std::thread::spawn(move || audio_worker_proc(receiver));
    sender
}

fn audio_worker_proc(receiver: Receiver<AudioRequest>) {
    let Ok(_com_apartment) = crate::audio::ComApartment::initialize() else {
        return;
    };

    let mut pending: Option<ResolvedRequest> = None;
    loop {
        let mut current = match pending.take() {
            Some(request) => request,
            None => {
                let Ok(request) = receiver.recv() else {
                    return;
                };
                resolve_request(request)
            }
        };

        let incoming = std::iter::from_fn(|| receiver.try_recv().ok()).map(resolve_request);
        pending = coalesce_batch(&mut current, incoming);

        if !request_is_current(
            current.enable_generation,
            HOOK_ENABLED.load(Ordering::SeqCst),
            AUDIO_ENABLE_GENERATION.load(Ordering::SeqCst),
        ) {
            continue;
        }

        if let Some(change) = crate::audio::adjust_volume_for_target(&current.target, current.delta)
        {
            crate::audio_osd::show(
                &change.title,
                change.percentage,
                change.muted,
                current.point,
            );
        }
    }
}

fn resolve_request(request: AudioRequest) -> ResolvedRequest {
    ResolvedRequest {
        point: request.point,
        delta: request.delta,
        enable_generation: request.enable_generation,
        target: crate::audio::identify_taskbar_target_at(request.point),
    }
}

fn merge_if_same_target(current: &mut ResolvedRequest, next: &ResolvedRequest) -> bool {
    if current.target != next.target
        || current.enable_generation != next.enable_generation
        || current.delta.signum() != next.delta.signum()
    {
        return false;
    }
    current.delta += next.delta;
    current.point = next.point;
    true
}

fn coalesce_batch(
    current: &mut ResolvedRequest,
    incoming: impl Iterator<Item = ResolvedRequest>,
) -> Option<ResolvedRequest> {
    incoming
        .take(MAX_COALESCED_REQUESTS - 1)
        .find(|next| !merge_if_same_target(current, next))
}

fn enqueue_audio_request(request: AudioRequest) -> bool {
    match AUDIO_REQUESTS.get_or_init(start_audio_worker).try_send(request) {
        Ok(()) => true,
        Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
    }
}

fn wheel_delta(mouse_data: i16) -> Option<f32> {
    if mouse_data == 0 {
        None
    } else {
        Some(f32::from(mouse_data) / 120.0 * 0.02)
    }
}

fn request_is_current(request_generation: u64, enabled: bool, current_generation: u64) -> bool {
    enabled && request_generation == current_generation
}

fn hook_thread_proc() {
    unsafe {
        let tid = windows::Win32::System::Threading::GetCurrentThreadId();
        HOOK_THREAD_ID.store(tid as isize, Ordering::SeqCst);

        let module =
            windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default();

        let hook = SetWindowsHookExW(
            WH_MOUSE_LL,
            Some(low_level_mouse_proc),
            Some(module.into()),
            0,
        );

        let hook = match hook {
            Ok(h) => h,
            Err(_) => {
                HOOK_THREAD_ID.store(0, Ordering::SeqCst);
                return;
            }
        };
        // Time to reach the taskbar for a hook that a report started.
        LAST_LOOK.store(GetTickCount(), Ordering::Relaxed);

        HOOK_HANDLE.store(hook.0 as isize, Ordering::SeqCst);

        let mut msg = MSG::default();
        loop {
            if !HOOK_ENABLED.load(Ordering::SeqCst) {
                break;
            }
            let code = GetMessageW(&mut msg, None, 0, 0).0;
            if code <= 0 || msg.message == WM_APP + 99 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let h = HOOK_HANDLE.swap(0, Ordering::SeqCst);
        if h != 0 {
            let _ = UnhookWindowsHookEx(HHOOK(h as *mut _));
        }
        HOOK_THREAD_ID.store(0, Ordering::SeqCst);
        // A report or a change of the setting that came while this thread
        // ended found it still there.
        if hook_wanted_now() {
            start_hook_thread();
        }
    }
}

unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && wparam.0 == WM_MOUSEWHEEL as usize && HOOK_ENABLED.load(Ordering::Relaxed) {
        let mouse = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let pt = mouse.pt;
        let hwnd = WindowFromPoint(pt);

        if crate::win32::is_taskbar_window(hwnd) {
            let mouse_data = (mouse.mouseData >> 16) as i16;
            if let Some(delta) = wheel_delta(mouse_data) {
                let request = AudioRequest {
                    point: pt,
                    delta,
                    enable_generation: AUDIO_ENABLE_GENERATION.load(Ordering::SeqCst),
                };
                if enqueue_audio_request(request) {
                    return LRESULT(1);
                }
            }
        }
    }

    if code >= 0 && wparam.0 == WM_MOUSEMOVE as usize {
        let mouse = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        look_for_pointer(mouse.pt);
    }

    let h = HOOK_HANDLE.load(Ordering::Relaxed);
    let hook = if h != 0 {
        Some(HHOOK(h as *mut _))
    } else {
        None
    };
    CallNextHookEx(hook, code, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hook_is_there_while_the_pointer_can_be_on_the_taskbar() {
        // No bridge, or none that reported yet: always, as long as the user wants it.
        assert!(hook_wanted(true, false, 90_000, 0));
        assert!(!hook_wanted(false, false, 90_000, 0));
        // With reports: on the taskbar, and a second longer.
        assert!(hook_wanted(true, true, 90_000, 90_000));
        assert!(hook_wanted(true, true, 90_999, 90_000));
        assert!(!hook_wanted(true, true, 91_000, 90_000));
        assert!(!hook_wanted(false, true, 90_000, 90_000));
        // The tick count starts again after 49.7 days.
        assert!(hook_wanted(true, true, 5, u32::MAX - 5));
        assert!(!hook_wanted(true, true, 2_000, u32::MAX - 5));
    }

    /// The pointer comes at `start`, leaves after `on_taskbar` ms, and moves on
    /// for `after` ms: how long the hook runs, one event each 8 ms.
    fn hook_time(start: u32, on_taskbar: u32, after: u32) -> u32 {
        let (mut last_over, mut last_look) = (start, start);
        let mut now = start;
        while now < start + on_taskbar + after {
            now += 8;
            if now - last_look >= LOOK_INTERVAL_MS {
                last_look = now;
                if now < start + on_taskbar {
                    last_over = now;
                } else if !hook_wanted(true, true, now, last_over) {
                    break;
                }
            }
        }
        now - start
    }

    #[test]
    fn the_hook_ends_about_a_second_after_the_pointer_left() {
        for on_taskbar in [0, 50, 400, 30_000] {
            let time = hook_time(1_000_000, on_taskbar, 60_000);
            let least = (on_taskbar + LINGER_MS).saturating_sub(LOOK_INTERVAL_MS + 8);
            let most = on_taskbar + LINGER_MS + 2 * LOOK_INTERVAL_MS + 8;
            assert!((least..=most).contains(&time), "{on_taskbar} ms on the taskbar: {time}");
        }
        // Still on the taskbar when it stops: the hook waits there.
        assert!(hook_time(1_000_000, 10_000, 0) >= 10_000);
    }
}
