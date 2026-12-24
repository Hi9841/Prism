//! PRISM PATCH 46: when a window draws. A window asks for a frame when it has
//! something to draw (`request_frame`), and nothing runs in between. The first
//! frame after a pause is drawn at once; the next ones wait for the vertical
//! blank, so there is at most one for each refresh of the display.

use std::{
    sync::{Condvar, LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use crate::util::ResultExt;
use anyhow::{Context, Result};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    Graphics::Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo},
    System::Performance::QueryPerformanceFrequency,
    UI::WindowsAndMessaging::PostMessageW,
};

use crate::{SafeHwnd, WM_GPUI_FRAME};

static QPC_TICKS_PER_SECOND: LazyLock<u64> = LazyLock::new(|| {
    let mut frequency = 0;
    // On systems that run Windows XP or later, the function will always succeed and
    // will thus never return zero.
    unsafe { QueryPerformanceFrequency(&mut frequency).unwrap() };
    frequency as u64
});

const VSYNC_INTERVAL_THRESHOLD: Duration = Duration::from_millis(1);
const DEFAULT_VSYNC_INTERVAL: Duration = Duration::from_micros(16_666); // ~60Hz
/// A visible window gets a frame this often even when nothing asked for one: a
/// lost request must not freeze it.
const HEARTBEAT: Duration = Duration::from_millis(250);

/// What the main thread and the vsync thread share.
struct Pacer {
    /// The window that takes `WM_GPUI_FRAME`, and its validation number.
    target: Option<(SafeHwnd, usize)>,
    interval: Duration,
    /// When the main thread began its last frame.
    last_frame: Option<Instant>,
    /// A `WM_GPUI_FRAME` waits in the queue of the main thread.
    queued: bool,
    /// The vsync thread must queue a frame at the next vertical blank.
    wanted: bool,
    /// A window was visible in the last frame.
    visible: bool,
}

static PACER: Mutex<Pacer> = Mutex::new(Pacer {
    target: None,
    interval: DEFAULT_VSYNC_INTERVAL,
    last_frame: None,
    queued: false,
    wanted: false,
    visible: false,
});
/// `wanted` or `visible` became true.
static PACER_CHANGED: Condvar = Condvar::new();

fn pacer() -> MutexGuard<'static, Pacer> {
    PACER.lock().unwrap_or_else(|error| error.into_inner())
}

impl Pacer {
    fn queue_frame(&mut self) {
        if self.queued {
            return;
        }
        if let Some((window, validation_number)) = &self.target {
            let posted = unsafe {
                PostMessageW(Some(window.as_raw()), WM_GPUI_FRAME, WPARAM(*validation_number), LPARAM(0))
            };
            self.queued = posted.log_err().is_some();
        }
    }

    fn want_next_blank(&mut self) {
        self.wanted = true;
        PACER_CHANGED.notify_one();
    }
}

/// A window has something to draw.
pub(crate) fn request_frame() {
    let mut pacer = pacer();
    if pacer.queued || pacer.wanted {
        return;
    }
    if pacer.last_frame.is_none_or(|last| last.elapsed() >= pacer.interval) {
        pacer.queue_frame();
    } else {
        pacer.want_next_blank();
    }
}

/// A window is about to show. It draws its first frame at once; the frame after
/// that finds it visible.
pub(crate) fn window_shown() {
    pacer().want_next_blank();
}

/// The main thread took a `WM_GPUI_FRAME`. A request from now on is for the next one.
pub(crate) fn frame_taken(visible: bool) {
    let mut pacer = pacer();
    pacer.queued = false;
    if visible && !pacer.visible {
        PACER_CHANGED.notify_one();
    }
    pacer.visible = visible;
}

/// The main thread begins to draw.
pub(crate) fn frame_begins() {
    pacer().last_frame = Some(Instant::now());
}

/// Starts the thread that waits for the vertical blank before a frame that comes
/// soon after another one. It sleeps while no window asks for frames, and while
/// no window is visible nothing wakes it.
pub(crate) fn begin_vsync_thread(target: SafeHwnd, validation_number: usize) {
    let interval =
        get_dwm_interval().context("Failed to get DWM interval").log_err().unwrap_or(DEFAULT_VSYNC_INTERVAL);
    {
        let mut pacer = pacer();
        pacer.target = Some((target, validation_number));
        pacer.interval = interval;
        // What asked for a frame before now.
        pacer.queue_frame();
    }
    std::thread::Builder::new().name("VSyncProvider".to_owned()).spawn(move || run(interval)).unwrap();
}

fn run(interval: Duration) {
    let mut last_blank = Instant::now();
    let mut state = pacer();
    loop {
        while !state.wanted {
            if state.visible {
                let (guard, timeout) = PACER_CHANGED
                    .wait_timeout(state, HEARTBEAT)
                    .unwrap_or_else(|error| error.into_inner());
                state = guard;
                if timeout.timed_out() {
                    state.queue_frame();
                }
            } else {
                state = PACER_CHANGED.wait(state).unwrap_or_else(|error| error.into_inner());
            }
        }
        drop(state);
        wait_for_vsync(interval, &mut last_blank);
        state = pacer();
        state.wanted = false;
        state.queue_frame();
    }
}

fn wait_for_vsync(interval: Duration, last_blank: &mut Instant) {
    let wait_succeeded = unsafe { DwmFlush() }.is_ok();
    // DwmFlush returns at once instead of at the vertical blank when the monitor
    // sleeps or is unplugged. Two blanks this close are not two refreshes.
    if !wait_succeeded || last_blank.elapsed() < VSYNC_INTERVAL_THRESHOLD {
        log::trace!("DwmFlush() took less time than expected");
        std::thread::sleep(interval);
    }
    *last_blank = Instant::now();
}

fn get_dwm_interval() -> Result<Duration> {
    let mut timing_info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut timing_info) }?;
    let interval = retrieve_duration(timing_info.qpcRefreshPeriod, *QPC_TICKS_PER_SECOND);
    // Check for interval values that are impossibly low. A 29 microsecond
    // interval was seen (from a qpcRefreshPeriod of 60).
    if interval < VSYNC_INTERVAL_THRESHOLD {
        Ok(retrieve_duration(
            timing_info.rateRefresh.uiDenominator as u64,
            timing_info.rateRefresh.uiNumerator as u64,
        ))
    } else {
        Ok(interval)
    }
}

#[inline]
fn retrieve_duration(counts: u64, ticks_per_second: u64) -> Duration {
    let ticks_per_microsecond = ticks_per_second / 1_000_000;
    Duration::from_micros(counts / ticks_per_microsecond)
}
