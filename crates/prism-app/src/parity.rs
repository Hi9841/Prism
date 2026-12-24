//! Parity capture mode: `prism --parity <fixture.json> <script.json> <scenario> <out-dir>`.
//!
//! Runs the real views on fixture data, with no backend hooks (no Win key, no
//! taskbar), in a window that is never activated and sits off-screen. The
//! script drives the window through GPUI's normal input path and captures
//! PNGs with PrintWindow, and writes the backend calls it recorded.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyWindowHandle, App, AppContext, Application, AsyncApp, Bounds, Keystroke, Modifiers, Point, Task, Timer,
    WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, point, px,
};
use prism_core::pixels::Bitmap;
use prism_ui::lib::bridge::{self, BackendEvent, BridgeResult, ShellHandle};
use prism_ui::lib::fixture::{self, Fixture};
use serde_json::Value;
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen,
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDC, ReleaseDC, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, GetWindowRect, IsWindowVisible, KillTimer, MSG, PostMessageW, SW_HIDE, SendMessageW, SetTimer, WM_DPICHANGED, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER,
    SetWindowPos, ShowWindow, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    WM_RBUTTONUP,
};
use windows::Win32::System::SystemServices::{MK_CONTROL, MK_LBUTTON, MK_RBUTTON};

/// Sets this thread's Ctrl key state (only the runner's own thread).
fn set_ctrl(down: bool) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{SetKeyboardState, VK_CONTROL, VK_LCONTROL, VK_NUMLOCK};
    let mut state = [0u8; 256];
    state[VK_NUMLOCK.0 as usize] = 1;
    if down {
        state[VK_CONTROL.0 as usize] = 0x80;
        state[VK_LCONTROL.0 as usize] = 0x80;
    }
    unsafe {
        let _ = SetKeyboardState(&state);
    }
}

/// Posts a mouse message to this process's own window (client coordinates).
fn post_mouse(hwnd: HWND, message: u32, keys: usize, at: Point<gpui::Pixels>) {
    let (x, y) = (f32::from(at.x).round() as i32, f32::from(at.y).round() as i32);
    let lparam = ((x as u16 as u32) | ((y as u16 as u32) << 16)) as i32 as isize;
    unsafe {
        let _ = PostMessageW(Some(hwnd), message, WPARAM(keys), LPARAM(lparam));
    }
}

/// Off every monitor: captures never appear on the desktop.
const PARK_X: i32 = -4000;
const PARK_Y: i32 = 100;
const PW_RENDERFULLCONTENT: u32 = 2;

struct ParityShell {
    hwnd: Cell<isize>,
    width: Cell<i32>,
    /// The display scale to simulate (96 = 100%), from the scenario's `dpi` or a `dpi` step.
    dpi: Cell<u32>,
}

impl ParityShell {
    fn hwnd(&self) -> HWND {
        HWND(self.hwnd.get() as *mut _)
    }

}

/// The physical size of the palette at a logical width and a display scale.
fn physical_size(width: i32, dpi: u32) -> (i32, i32) {
    let scale = |length: i32| length * dpi as i32 / 96;
    (scale(width), scale(prism_core::palette_window::DEFAULT_LOGICAL_HEIGHT as i32))
}

fn place(hwnd: HWND, width: i32, dpi: u32) {
    let (width, height) = physical_size(width, dpi);
    unsafe {
        let _ = SetWindowPos(hwnd, None, PARK_X, PARK_Y, width, height, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// Tells the window that its display has another scale, as Windows does when it moves there.
fn simulate_display_scale(hwnd: HWND, width: i32, dpi: u32) {
    let (width, height) = physical_size(width, dpi);
    let frame = RECT { left: PARK_X, top: PARK_Y, right: PARK_X + width, bottom: PARK_Y + height };
    let dpi = (dpi | dpi << 16) as usize;
    unsafe { SendMessageW(hwnd, WM_DPICHANGED, Some(WPARAM(dpi)), Some(LPARAM(&frame as *const RECT as isize))) };
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn QueryProcessCycleTime(process: HANDLE, cycles: *mut u64) -> windows::core::BOOL;
}

/// CPU cycles that all threads of this process have used.
fn process_cycles() -> u64 {
    let mut cycles = 0;
    let _ = unsafe { QueryProcessCycleTime(windows::Win32::System::Threading::GetCurrentProcess(), &mut cycles) };
    cycles
}

impl bridge::Shell for ParityShell {
    fn present_palette(&self, cx: &mut App) -> BridgeResult<bool> {
        // Native moves run outside GPUI updates (see shell::GpuiShell::present).
        let hwnd = self.hwnd.get();
        let (width, dpi) = (self.width.get(), self.dpi.get());
        cx.spawn(async move |_: &mut AsyncApp| {
            place(HWND(hwnd as *mut _), width, dpi);
            unsafe {
                let _ = ShowWindow(HWND(hwnd as *mut _), SW_SHOWNOACTIVATE);
            }
        })
        .detach();
        Ok(true)
    }

    fn hide_palette(&self, _cx: &mut App) -> BridgeResult<()> {
        fixture::record("hide_palette", serde_json::json!({}));
        unsafe {
            let _ = ShowWindow(self.hwnd(), SW_HIDE);
        }
        Ok(())
    }

    fn is_window_visible(&self, _cx: &mut App) -> bool {
        unsafe { IsWindowVisible(self.hwnd()) }.as_bool()
    }

    fn set_always_on_top(&self, on: bool, _cx: &mut App) -> BridgeResult<()> {
        fixture::record("plugin:window|set_always_on_top", serde_json::json!({ "value": on }));
        Ok(())
    }

    fn set_window_width(&self, width: u32, cx: &mut App) -> BridgeResult<()> {
        fixture::record("set_window_width", serde_json::json!({ "width": width }));
        self.width.set(width as i32);
        let (hwnd, dpi) = (self.hwnd.get(), self.dpi.get());
        cx.spawn(async move |_: &mut AsyncApp| place(HWND(hwnd as *mut _), width as i32, dpi)).detach();
        Ok(())
    }

    fn set_taskbar_alignment(&self, alignment: &str, _cx: &mut App) -> BridgeResult<()> {
        fixture::record("set_taskbar_alignment", serde_json::json!({ "alignment": alignment }));
        Ok(())
    }

    fn start_file_drag(&self, paths: Vec<String>, _cx: &mut App) -> Task<BridgeResult<bool>> {
        fixture::record("start_file_drag", serde_json::json!({ "paths": paths }));
        Task::ready(Ok(false))
    }

    fn quit(&self, _cx: &mut App) -> Task<BridgeResult<()>> {
        fixture::record("quit_app", serde_json::json!({}));
        Task::ready(Ok(()))
    }

    fn app_version(&self) -> String {
        fixture::get().map(|f| f.version.clone()).unwrap_or_default()
    }

    fn window_activation_changed(&self, _active: bool, _cx: &mut App) {}

    fn palette_held_open(&self) -> bool {
        true
    }
}

/// Captures the window's client area through PrintWindow.
fn capture(hwnd: HWND) -> Result<Bitmap, String> {
    unsafe {
        let mut rect = Default::default();
        GetWindowRect(hwnd, &mut rect).map_err(|e| e.to_string())?;
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        if width <= 0 || height <= 0 {
            return Err("bad capture size".into());
        }
        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bitmap) => bitmap,
            Err(error) => {
                let _ = DeleteDC(dc);
                ReleaseDC(None, screen);
                return Err(error.to_string());
            }
        };
        let previous = SelectObject(dc, bitmap.into());
        let ok = PrintWindow(hwnd, dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let len = (width as usize).saturating_mul(height as usize).saturating_mul(4);
        let pixels = if ok && !bits.is_null() {
            Some(std::slice::from_raw_parts(bits as *const u8, len).to_vec())
        } else {
            None
        };
        SelectObject(dc, previous);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
        let mut bgra = pixels.ok_or_else(|| "PrintWindow failed".to_string())?;

        for px in bgra.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        Bitmap::new(width as u32, height as u32, bgra).ok_or_else(|| "bad capture size".into())
    }
}

fn key_event(window: &mut gpui::Window, spec: &str, cx: &mut App) {
    match Keystroke::parse(spec) {
        Ok(keystroke) => {
            window.dispatch_keystroke(keystroke.clone(), cx);
            // The release: GPUI clicks a focused element on Enter or Space key-up.
            window.dispatch_key_up(keystroke, cx);
        }
        Err(error) => eprintln!("parity key '{spec}' was not parsed: {error}"),
    }
}

thread_local! {
    /// When the late key was set, its delay, the key, and what handles it.
    static LATE_KEY: RefCell<Option<(Instant, Duration, String, AnyWindowHandle, AsyncApp)>> = const { RefCell::new(None) };
}

/// Presses a key from a `WM_TIMER`. The keys of the other steps come as posted messages; Windows
/// returns a timer, as it returns the real keyboard and mouse, only when no posted message is left.
fn set_late_key(key: &str, after: Duration, window: AnyWindowHandle, cx: &AsyncApp) {
    unsafe extern "system" fn press(_: HWND, _: u32, timer: usize, _: u32) {
        let _ = unsafe { KillTimer(None, timer) };
        let Some((set, after, key, window, mut cx)) = LATE_KEY.take() else { return };
        eprintln!("late key '{key}' waited {:?}", set.elapsed().saturating_sub(after));
        let _ = cx.update_window(window, |_, window, cx| key_event(window, &key, cx));
    }
    LATE_KEY.set(Some((Instant::now(), after, key.to_owned(), window, cx.clone())));
    unsafe { SetTimer(None, 0, after.as_millis() as u32, Some(press)) };
}

/// A message loop of its own, as a dialog or a drag runs it.
fn run_modal_loop(time: Duration) {
    let end = Instant::now() + time;
    let mut msg = MSG::default();
    while Instant::now() < end && unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
        unsafe { DispatchMessageW(&msg) };
    }
}

fn point_of(value: &Value) -> Point<gpui::Pixels> {
    let x = value.get(0).and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let y = value.get(1).and_then(Value::as_f64).unwrap_or(0.0) as f32;
    point(px(x), px(y))
}

async fn run_steps(steps: Vec<Value>, window: AnyWindowHandle, shell: Rc<ParityShell>, out: PathBuf, cx: &mut AsyncApp) -> Result<(), String> {
    let mut pressed = false;
    for step in steps {
        if let Some(ms) = step.get("wait").and_then(Value::as_u64) {
            Timer::after(Duration::from_millis(ms)).await;
            continue;
        }
        if let Some(dpi) = step.get("dpi").and_then(Value::as_u64) {
            shell.dpi.set(dpi as u32);
            simulate_display_scale(shell.hwnd(), shell.width.get(), dpi as u32);
        } else if step.get("open").is_some() {
            cx.update(|cx| bridge::emit_event(BackendEvent::Toggle { open: true }, cx)).map_err(|e| e.to_string())?;
        } else if let Some(text) = step.get("type").and_then(Value::as_str) {
            let text = text.to_owned();
            cx.update_window(window, |_, window, cx| {
                for ch in text.chars() {
                    let keystroke = Keystroke {
                        modifiers: Modifiers::none(),
                        key: ch.to_lowercase().to_string(),
                        key_char: Some(ch.to_string()),
                    };
                    window.dispatch_keystroke(keystroke, cx);
                }
            })
            .map_err(|e| e.to_string())?;
        } else if let Some(spec) = step.get("key").and_then(Value::as_str) {
            let spec = spec.to_owned();
            cx.update_window(window, |_, window, cx| key_event(window, &spec, cx)).map_err(|e| e.to_string())?;
        } else if let Some(key) = step.get("late_key").and_then(Value::as_str) {
            let after = step.get("after").and_then(Value::as_u64).unwrap_or(10);
            set_late_key(key, Duration::from_millis(after), window, cx);
        } else if let Some(ms) = step.get("modal_loop").and_then(Value::as_u64) {
            run_modal_loop(Duration::from_millis(ms));
        } else if let Some(position) = step.get("move") {
            let mouse = point_of(position);
            post_mouse(shell.hwnd(), WM_MOUSEMOVE, if pressed { MK_LBUTTON.0 as usize } else { 0 }, mouse);
        } else if let Some(position) = step.get("down") {
            let mouse = point_of(position);
            pressed = true;
            post_mouse(shell.hwnd(), WM_MOUSEMOVE, 0, mouse);
            post_mouse(shell.hwnd(), WM_LBUTTONDOWN, MK_LBUTTON.0 as usize, mouse);
        } else if let Some(position) = step.get("up") {
            let mouse = point_of(position);
            pressed = false;
            post_mouse(shell.hwnd(), WM_LBUTTONUP, 0, mouse);
        } else if let Some(position) = step.get("click") {
            let mouse = point_of(position);
            let right = step.get("button").and_then(Value::as_str) == Some("right");
            let (down, up, flag) =
                if right { (WM_RBUTTONDOWN, WM_RBUTTONUP, MK_RBUTTON.0) } else { (WM_LBUTTONDOWN, WM_LBUTTONUP, MK_LBUTTON.0) };
            post_mouse(shell.hwnd(), WM_MOUSEMOVE, 0, mouse);
            post_mouse(shell.hwnd(), down, flag as usize, mouse);
            Timer::after(Duration::from_millis(16)).await;
            post_mouse(shell.hwnd(), up, 0, mouse);
        } else if let Some(wheel) = step.get("wheel") {
            // Chromium deltaY in CSS px: one notch (120) is 100 px.
            let delta_y = wheel.get(2).and_then(Value::as_f64).unwrap_or(0.0);
            let ctrl = step.get("ctrl").and_then(Value::as_bool).unwrap_or(false);
            let mouse = point_of(wheel);
            let notches = (-delta_y / 100.0 * 120.0).round() as i16;
            let mut screen = POINT { x: f32::from(mouse.x) as i32, y: f32::from(mouse.y) as i32 };
            unsafe {
                let _ = ClientToScreen(shell.hwnd(), &mut screen);
            }
            let keys = if ctrl { MK_CONTROL.0 as usize } else { 0 };
            let wparam = ((notches as u16 as usize) << 16) | keys;
            let lparam = ((screen.x as u16 as u32) | ((screen.y as u16 as u32) << 16)) as i32 as isize;
            // GPUI reads modifiers from this thread's key state, not from the message.
            set_ctrl(ctrl);
            // `times` messages, `every` milliseconds apart, as a touchpad sends them.
            for sent in 0..step.get("times").and_then(Value::as_u64).unwrap_or(1) {
                if sent > 0 {
                    Timer::after(Duration::from_millis(step.get("every").and_then(Value::as_u64).unwrap_or(16))).await;
                }
                unsafe {
                    let _ = PostMessageW(Some(shell.hwnd()), WM_MOUSEWHEEL, WPARAM(wparam), LPARAM(lparam));
                }
            }
            Timer::after(Duration::from_millis(60)).await;
            set_ctrl(false);
        } else if step.get("info").is_some() {
            let hwnd = shell.hwnd();
            let mut window_rect = Default::default();
            let mut client_rect = Default::default();
            unsafe {
                let _ = GetWindowRect(hwnd, &mut window_rect);
                let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client_rect);
            }
            let viewport = cx
                .update_window(window, |_, window, _| (window.viewport_size(), window.bounds(), window.scale_factor(), window.focused_bounds()))
                .map_err(|e| e.to_string())?;
            eprintln!("parity-info cycles={} window={window_rect:?} client={client_rect:?} gpui={viewport:?}", process_cycles());
        } else if let Some(name) = step.get("capture").and_then(Value::as_str) {
            // Let pending frames land.
            Timer::after(Duration::from_millis(120)).await;
            let image = capture(shell.hwnd())?;
            let png = image.to_png().ok_or("no PNG encoder")?;
            std::fs::write(out.join(format!("{name}.png")), png).map_err(|e| e.to_string())?;
        }
        Timer::after(Duration::from_millis(30)).await;
    }
    Ok(())
}

pub fn run(args: &[String]) {
    let [fixture_path, script_path, scenario_name, out_dir] = args else {
        eprintln!("usage: prism --parity <fixture.json> <script.json> <scenario> <out-dir>");
        std::process::exit(2);
    };
    let fixture: Fixture = serde_json::from_str(&std::fs::read_to_string(fixture_path).expect("read fixture"))
        .expect("parse fixture");
    let script: Value = serde_json::from_str(&std::fs::read_to_string(script_path).expect("read script")).expect("parse script");
    let scenario = script
        .get("scenarios")
        .and_then(Value::as_array)
        .and_then(|list| list.iter().find(|s| s.get("name").and_then(Value::as_str) == Some(scenario_name.as_str())))
        .cloned()
        .expect("scenario");
    let backdrop = scenario.get("backdrop").or_else(|| script.get("backdrop")).and_then(Value::as_str).unwrap_or("#1c1d22");
    let dpi = scenario.get("dpi").and_then(Value::as_u64).unwrap_or(96) as u32;
    let out = PathBuf::from(out_dir);
    std::fs::create_dir_all(&out).expect("create out dir");
    fixture::install(fixture);
    prism_ui::gfx::enable_parity(prism_ui::gfx::ParityOptions { backdrop: parse_hex(backdrop) });

    let scenario_label = scenario_name.clone();
    Application::new().with_assets(prism_ui::gfx::Assets).run(move |cx: &mut App| {
        prism_ui::components::text_input::bind_keys(cx);
        bridge::install_event_hub(cx);
        let shell = Rc::new(ParityShell { hwnd: Cell::new(0), width: Cell::new(640), dpi: Cell::new(dpi) });
        cx.set_global(ShellHandle(shell.clone()));
        prism_ui::state::app::install(cx);
        prism_ui::state::palette::install(cx);
        let window_shell = shell.clone();
        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(PARK_X as f32), px(PARK_Y as f32)),
                        crate::shell::initial_window_size(),
                    ))),
                    titlebar: None,
                    kind: WindowKind::PopUp,
                    is_movable: false,
                    is_resizable: false,
                    is_minimizable: false,
                    window_background: WindowBackgroundAppearance::Transparent,
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                move |window, cx| {
                    window_shell.hwnd.set(crate::hwnd_of(window).0 as isize);
                    cx.new(|cx| prism_ui::app::Launcher::new(window, cx))
                },
            )
            .expect("open window");
        crate::shell::remove_frame(shell.hwnd());
        let any_window: AnyWindowHandle = window.into();
        let steps = scenario.get("steps").and_then(Value::as_array).cloned().unwrap_or_default();
        cx.spawn(async move |cx| {
            if dpi != 96 {
                simulate_display_scale(shell.hwnd(), shell.width.get(), dpi);
            }
            crate::settings_loaded(cx).await;
            let calls_path = out.join(format!("{scenario_label}.calls.json"));
            if let Err(error) = run_steps(steps, any_window, shell, out, cx).await {
                eprintln!("parity: {error}");
            }
            let calls = fixture::take_calls();
            let _ = std::fs::write(calls_path, serde_json::to_string(&calls).unwrap_or_default());
            let _ = cx.update(|cx| cx.quit());
        })
        .detach();
    });
}

/// A color as `#rrggbb`, or `transparent`: then only what Prism itself draws is in the window.
fn parse_hex(hex: &str) -> gpui::Rgba {
    if hex == "transparent" {
        return gpui::Rgba { r: 0.0, g: 0.0, b: 0.0, a: 0.0 };
    }
    let value = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0x1c1d22);
    gpui::Rgba {
        r: ((value >> 16) & 0xff) as f32 / 255.0,
        g: ((value >> 8) & 0xff) as f32 / 255.0,
        b: (value & 0xff) as f32 / 255.0,
        a: 1.0,
    }
}
