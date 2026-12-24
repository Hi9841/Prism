//! The bridge DLL that Prism loads into Explorer.
//!
//! It has no standard library: a few KB in place of 220 KB, and nothing that runs at load or per thread. A panic
//! cannot end Explorer, because no panic path is left: `panic` calls a function that does not exist, so the
//! link of this DLL fails when the compiler keeps one. Use `get`, iterators and `Option` in place of indexing.

#![no_std]
#![allow(non_snake_case)]
// LNK4216: the entry point is also an export. Harmless.
#![allow(linker_messages)]

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

mod protocol;
use protocol::*;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    extern "C" {
        /// Not defined: "unresolved external symbol" here means that some code in this DLL can panic.
        fn prism_shell_hook_must_not_panic() -> !;
    }
    unsafe { prism_shell_hook_must_not_panic() }
}

const DLL_PROCESS_ATTACH: u32 = 1;

/// The entry point (`/ENTRY` in build.rs). Nothing to set up; Windows need not call it for each thread.
#[no_mangle]
unsafe extern "system" fn DllMain(module: *mut c_void, reason: u32, _: *mut c_void) -> i32 {
    if reason == DLL_PROCESS_ATTACH {
        let _ = DisableThreadLibraryCalls(module);
    }
    1
}

type Hhook = *mut c_void;
type Hwnd = *mut c_void;
type Hbitmap = *mut c_void;

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    point: Point,
    private: u32,
}

#[repr(C)]
struct MouseHookStruct {
    point: Point,
    window: Hwnd,
    hit_test_code: u32,
    extra_info: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Default)]
struct BitmapInfoHeader {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bit_count: u16,
    compression: u32,
    size_image: u32,
    x_pixels_per_meter: i32,
    y_pixels_per_meter: i32,
    colors_used: u32,
    colors_important: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RgbQuad {
    blue: u8,
    green: u8,
    red: u8,
    reserved: u8,
}

#[repr(C)]
#[derive(Default)]
struct BitmapInfo {
    header: BitmapInfoHeader,
    colors: [RgbQuad; 1],
}

const HC_ACTION: i32 = 0;
const HWND_MESSAGE: Hwnd = -3isize as Hwnd;
const WM_NULL: u32 = 0;
const WM_SYSCOMMAND: u32 = 0x0112;
const WM_HOTKEY: u32 = 0x0312;
const WM_LBUTTONDOWN: usize = 0x0201;
const WM_LBUTTONUP: usize = 0x0202;
const WM_CLOSE: u32 = 0x0010;
const WM_SETTINGCHANGE: u32 = 0x001A;
const STM_SETIMAGE: u32 = 0x0172;
const STM_GETIMAGE: u32 = 0x0173;
const IMAGE_BITMAP: usize = 0;
const SC_TASKLIST: usize = 0xF130;
/// The pointer report is a hint to re-read the Start rect; a few per second
/// keep the rect current without loading Explorer's input thread.
const TASKBAR_POINTER_INTERVAL_MS: u32 = 200;
const MOD_ALT: u32 = 0x0001;
const MOD_CONTROL: u32 = 0x0002;
const MOD_SHIFT: u32 = 0x0004;
const MOD_WIN: u32 = 0x0008;
const MOD_KEY_MASK: u32 = MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN;
const VK_S: u16 = 0x53;
const VK_Q: u16 = 0x51;
const VK_ESCAPE: u16 = 0x1B;
const WS_POPUP: u32 = 0x8000_0000;
const SS_BITMAP: u32 = 0x0000_000e;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_TOPMOST: u32 = 0x0000_0008;
const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
const SW_HIDE: i32 = 0;
const SW_SHOWNOACTIVATE: i32 = 4;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_ASYNCWINDOWPOS: u32 = 0x4000;
const SWP_SHOWWINDOW: u32 = 0x0040;
const HWND_TOPMOST: Hwnd = -1isize as Hwnd;
const DIB_RGB_COLORS: u32 = 0;
const BI_RGB: u32 = 0;
const SRCCOPY: u32 = 0x00cc_0020;
const CAPTUREBLT: u32 = 0x4000_0000;
const ICON_TARGET_EDGE: i32 = 24;
static BRIDGE_MESSAGE_ID: AtomicU32 = AtomicU32::new(0);
static START_RECT_LEFT: AtomicI32 = AtomicI32::new(0);
static START_RECT_TOP: AtomicI32 = AtomicI32::new(0);
static START_RECT_RIGHT: AtomicI32 = AtomicI32::new(0);
static START_RECT_BOTTOM: AtomicI32 = AtomicI32::new(0);
static START_RECT_READY: AtomicBool = AtomicBool::new(false);
static SEARCH_RECT_LEFT: AtomicI32 = AtomicI32::new(0);
static SEARCH_RECT_TOP: AtomicI32 = AtomicI32::new(0);
static SEARCH_RECT_RIGHT: AtomicI32 = AtomicI32::new(0);
static SEARCH_RECT_BOTTOM: AtomicI32 = AtomicI32::new(0);
static SEARCH_RECT_READY: AtomicBool = AtomicBool::new(false);
static START_PRESS_CAPTURED: AtomicBool = AtomicBool::new(false);
static LAST_TASKBAR_POINTER_MS: AtomicU32 = AtomicU32::new(0);
/// Prism released Explorer's bare-Win and Ctrl+Esc hotkeys. If Explorer
/// registers them again, their first WM_HOTKEY goes to Prism and they are
/// released again on the thread that owns them.
static START_HOTKEYS_RELEASED: AtomicBool = AtomicBool::new(false);
static ICON_WINDOW: Lock<usize> = Lock::new(0);
static ICON_BITMAP: Lock<usize> = Lock::new(0);
static ICON_BACKGROUND: Lock<Option<(i32, i32, Bytes)>> = Lock::new(None);
static ICON_REFRESH_PENDING: AtomicBool = AtomicBool::new(false);

const BRIDGE_MESSAGE: &[u16] = &ascii_wide::<{ BRIDGE_MESSAGE_NAME.len() + 1 }>(BRIDGE_MESSAGE_NAME);
const OBSERVER_CLASS: &[u16] = &ascii_wide::<{ OBSERVER_CLASS_NAME.len() + 1 }>(OBSERVER_CLASS_NAME);

/// A NUL-terminated UTF-16 copy of an ASCII name, made at compile time.
const fn ascii_wide<const N: usize>(name: &str) -> [u16; N] {
    let bytes = name.as_bytes();
    let mut wide = [0u16; N];
    let mut index = 0;
    while index < bytes.len() {
        wide[index] = bytes[index] as u16;
        index += 1;
    }
    wide
}

const PIN_VERB: &[u16] = &ascii_wide::<11>("taskbarpin");
const UNPIN_VERB: &[u16] = &ascii_wide::<13>("taskbarunpin");
const STATIC_CLASS: &[u16] = &[83, 116, 97, 116, 105, 99, 0];
const ICON_WINDOW_TITLE: &[u16] = &[
    80, 114, 105, 115, 109, 46, 83, 116, 97, 114, 116, 73, 99, 111, 110, 83, 104, 101, 108, 108,
    79, 118, 101, 114, 108, 97, 121, 46, 118, 49, 0,
];
const TASKBAR_CLASS: &[u16] = &[
    83, 104, 101, 108, 108, 95, 84, 114, 97, 121, 87, 110, 100, 0,
];

#[link(name = "user32")]
extern "system" {
    fn CallNextHookEx(hhook: Hhook, code: i32, wparam: usize, lparam: isize) -> isize;
    fn FindWindowExW(parent: Hwnd, child_after: Hwnd, class: *const u16, title: *const u16)
        -> Hwnd;
    fn PostMessageW(window: Hwnd, message: u32, wparam: usize, lparam: isize) -> i32;
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn UnregisterHotKey(window: Hwnd, id: i32) -> i32;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Hwnd,
        menu: *mut c_void,
        instance: *mut c_void,
        param: *mut c_void,
    ) -> Hwnd;
    fn DestroyWindow(window: Hwnd) -> i32;
    fn FindWindowW(class_name: *const u16, window_name: *const u16) -> Hwnd;
    fn GetDC(window: Hwnd) -> *mut c_void;
    fn InvalidateRect(window: Hwnd, rect: *const Rect, erase: i32) -> i32;
    fn ReleaseDC(window: Hwnd, dc: *mut c_void) -> i32;
    fn SendMessageW(window: Hwnd, message: u32, wparam: usize, lparam: isize) -> isize;
    fn SetWindowPos(
        window: Hwnd,
        insert_after: Hwnd,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        flags: u32,
    ) -> i32;
    fn ShowWindow(window: Hwnd, command: i32) -> i32;
    fn SetForegroundWindow(window: Hwnd) -> i32;
    fn AllowSetForegroundWindow(process_id: u32) -> i32;
    fn GetWindowThreadProcessId(window: Hwnd, process_id: *mut u32) -> u32;
    fn IsWindowVisible(window: Hwnd) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn BitBlt(
        destination: *mut c_void,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        source: *mut c_void,
        source_x: i32,
        source_y: i32,
        operation: u32,
    ) -> i32;
    fn CreateCompatibleDC(dc: *mut c_void) -> *mut c_void;
    fn CreateDIBSection(
        dc: *mut c_void,
        info: *const BitmapInfo,
        usage: u32,
        bits: *mut *mut c_void,
        section: *mut c_void,
        offset: u32,
    ) -> Hbitmap;
    fn DeleteDC(dc: *mut c_void) -> i32;
    fn DeleteObject(object: *mut c_void) -> i32;
    fn SelectObject(dc: *mut c_void, object: *mut c_void) -> *mut c_void;
}

#[link(name = "kernel32")]
extern "system" {
    fn AcquireSRWLockExclusive(lock: *mut *mut c_void);
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *const c_void,
        creation: u32,
        flags: u32,
        template: *mut c_void,
    ) -> *mut c_void;
    fn DeleteFileW(name: *const u16) -> i32;
    fn DisableThreadLibraryCalls(module: *mut c_void) -> i32;
    fn GetEnvironmentVariableW(name: *const u16, buffer: *mut u16, size: u32) -> u32;
    fn GetFileSizeEx(file: *mut c_void, size: *mut i64) -> i32;
    fn GetModuleHandleW(module_name: *const u16) -> *mut c_void;
    fn GetProcessHeap() -> *mut c_void;
    fn GetTickCount() -> u32;
    fn HeapAlloc(heap: *mut c_void, flags: u32, bytes: usize) -> *mut c_void;
    fn HeapFree(heap: *mut c_void, flags: u32, memory: *mut c_void) -> i32;
    fn MultiByteToWideChar(
        code_page: u32,
        flags: u32,
        source: *const u8,
        source_bytes: i32,
        wide: *mut u16,
        wide_units: i32,
    ) -> i32;
    fn ReadFile(
        file: *mut c_void,
        buffer: *mut u8,
        bytes: u32,
        read: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn ReleaseSRWLockExclusive(lock: *mut *mut c_void);
    fn Sleep(milliseconds: u32);
}

// `memcpy`, `memset`, `__chkstk` and `_fltused`, which the compiler asks for: the static C runtime has them. Its
// startup code stays out, because the entry point is `DllMain`.
#[link(name = "libcmt")]
#[link(name = "libvcruntime")]
extern "C" {}

#[repr(C)]
struct ShellExecuteInfoW {
    cb_size: u32,
    f_mask: u32,
    hwnd: Hwnd,
    verb: *const u16,
    file: *const u16,
    parameters: *const u16,
    directory: *const u16,
    show: i32,
    inst_app: *mut c_void,
    id_list: *mut c_void,
    class: *const u16,
    key_class: *mut c_void,
    hot_key: u32,
    icon_or_monitor: *mut c_void,
    process: *mut c_void,
}

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const CLSID_TASKBAND_PIN: Guid = Guid {
    data1: 0x90aa3a4e,
    data2: 0x1cba,
    data3: 0x4233,
    data4: [0xb8, 0xbb, 0x53, 0x57, 0x73, 0xd4, 0x84, 0x49],
};

const IID_IPINNED_LIST3: Guid = Guid {
    data1: 0x0dd79ae2,
    data2: 0xd156,
    data3: 0x45d4,
    data4: [0x9e, 0xeb, 0x3b, 0x54, 0x97, 0x69, 0xe9, 0x40],
};

#[repr(C)]
struct IPinnedList3Vtbl {
    QueryInterface: unsafe extern "system" fn(this: *mut c_void, riid: *const Guid, ppv: *mut *mut c_void) -> i32,
    AddRef: unsafe extern "system" fn(this: *mut c_void) -> u32,
    Release: unsafe extern "system" fn(this: *mut c_void) -> u32,
    Other: [usize; 13],
    Modify: unsafe extern "system" fn(
        this: *mut c_void,
        unpin: *const c_void,
        pin: *const c_void,
        caller: i32,
    ) -> i32,
}

#[repr(C)]
struct IPinnedList3 {
    vtbl: *const IPinnedList3Vtbl,
}

#[link(name = "shell32")]
extern "system" {
    fn ILCreateFromPathW(path: *const u16) -> *mut c_void;
    fn ILFree(pidl: *mut c_void);
    fn ShellExecuteExW(info: *mut ShellExecuteInfoW) -> i32;
    fn ShellExecuteW(
        hwnd: Hwnd,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show_cmd: i32,
    ) -> isize;
}

#[link(name = "ole32")]
extern "system" {
    fn CoCreateInstance(
        rclsid: *const Guid,
        punkouter: *mut c_void,
        dwclscontext: u32,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> i32;
    fn CoInitialize(pvreserved: *mut c_void) -> i32;
    fn CoUninitialize();
}

/// A value that one thread at a time changes. Not reentrant, as `std::sync::Mutex`.
struct Lock<T> {
    raw: UnsafeCell<*mut c_void>,
    value: UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for Lock<T> {}

impl<T> Lock<T> {
    const fn new(value: T) -> Self {
        // A null pointer is `SRWLOCK_INIT`.
        Self { raw: UnsafeCell::new(core::ptr::null_mut()), value: UnsafeCell::new(value) }
    }

    /// Runs `change` with the lock held. `change` cannot unwind (no panics here), so the release always runs.
    fn with<R>(&self, change: impl FnOnce(&mut T) -> R) -> R {
        unsafe {
            AcquireSRWLockExclusive(self.raw.get());
            let result = change(&mut *self.value.get());
            ReleaseSRWLockExclusive(self.raw.get());
            result
        }
    }

    fn set(&self, value: T) {
        // The old value drops after the release.
        let _old = self.with(|current| core::mem::replace(current, value));
    }
}

/// A block of the process heap.
struct Bytes {
    start: *mut u8,
    len: usize,
}

unsafe impl Send for Bytes {}

impl Bytes {
    /// `len` zero bytes; `None` when there is no memory.
    fn zeroed(len: usize) -> Option<Self> {
        const HEAP_ZERO_MEMORY: u32 = 8;
        let start = unsafe { HeapAlloc(GetProcessHeap(), HEAP_ZERO_MEMORY, len) }.cast::<u8>();
        (!start.is_null()).then_some(Self { start, len })
    }

    fn copy_of(source: &[u8]) -> Option<Self> {
        let copy = Self::zeroed(source.len())?;
        unsafe { core::ptr::copy_nonoverlapping(source.as_ptr(), copy.start, source.len()) };
        Some(copy)
    }
}

impl Drop for Bytes {
    fn drop(&mut self) {
        unsafe { HeapFree(GetProcessHeap(), 0, self.start.cast()) };
    }
}

impl Deref for Bytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.start, self.len) }
    }
}

impl DerefMut for Bytes {
    fn deref_mut(&mut self) -> &mut [u8] {
        unsafe { core::slice::from_raw_parts_mut(self.start, self.len) }
    }
}

const MAX_PATH_UNITS: usize = 512;

/// A NUL-terminated UTF-16 path.
struct WidePath {
    units: [u16; MAX_PATH_UNITS],
    len: usize,
}

impl WidePath {
    const EMPTY: Self = Self { units: [0; MAX_PATH_UNITS], len: 0 };

    /// The value of an environment variable; `None` when it is not set or does not fit.
    fn from_env(name: &str) -> Option<Self> {
        let mut wide_name = Self::EMPTY;
        wide_name.push(name)?;
        let mut path = Self::EMPTY;
        let len = unsafe {
            GetEnvironmentVariableW(wide_name.as_ptr(), path.units.as_mut_ptr(), MAX_PATH_UNITS as u32)
        } as usize;
        if len == 0 || len >= MAX_PATH_UNITS {
            return None;
        }
        path.len = len;
        Some(path)
    }

    fn push(&mut self, text: &str) -> Option<()> {
        for unit in text.encode_utf16() {
            // The last unit stays 0.
            if self.len >= MAX_PATH_UNITS - 1 {
                return None;
            }
            *self.units.get_mut(self.len)? = unit;
            self.len += 1;
        }
        Some(())
    }

    /// `self` with `\part` added.
    fn join(mut self, part: &str) -> Option<Self> {
        let last = self.len.checked_sub(1).and_then(|last| self.units.get(last)).copied();
        if last != Some(u16::from(b'\\')) && last != Some(u16::from(b'/')) {
            self.push("\\")?;
        }
        self.push(part)?;
        Some(self)
    }

    fn as_ptr(&self) -> *const u16 {
        self.units.as_ptr()
    }

    /// The whole file, or `None` when it cannot be read or is larger than `limit`.
    fn read(&self, limit: usize) -> Option<Bytes> {
        const GENERIC_READ: u32 = 0x8000_0000;
        const FILE_SHARE_ALL: u32 = 7;
        const OPEN_EXISTING: u32 = 3;
        const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
        unsafe {
            let file = CreateFileW(
                self.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_ALL,
                core::ptr::null(),
                OPEN_EXISTING,
                0,
                core::ptr::null_mut(),
            );
            if file == INVALID_HANDLE_VALUE {
                return None;
            }
            let bytes = read_open_file(file, limit);
            let _ = CloseHandle(file);
            bytes
        }
    }
}

unsafe fn read_open_file(file: *mut c_void, limit: usize) -> Option<Bytes> {
    const CHUNK: usize = 1 << 20;
    let mut size = 0i64;
    if GetFileSizeEx(file, &mut size) == 0 {
        return None;
    }
    let size = usize::try_from(size).ok().filter(|size| *size <= limit)?;
    let mut bytes = Bytes::zeroed(size)?;
    let mut filled = 0;
    while let Some(rest) = bytes.get_mut(filled..).filter(|rest| !rest.is_empty()) {
        let mut read = 0u32;
        let want = rest.len().min(CHUNK) as u32;
        if ReadFile(file, rest.as_mut_ptr(), want, &mut read, core::ptr::null_mut()) == 0 || read == 0 {
            // An error, or the file got shorter after its size was read.
            return None;
        }
        filled += read as usize;
    }
    Some(bytes)
}

/// The custom Start icon file (`icon_file_path` in prism-core).
fn icon_file() -> Option<WidePath> {
    WidePath::from_env("APPDATA")?.join(DATA_DIR_NAME)?.join(START_ICON_FILE)
}

/// The pin request file (`pin_target_path` in prism-core).
fn pin_target_file() -> Option<WidePath> {
    match WidePath::from_env("LOCALAPPDATA").or_else(|| WidePath::from_env("APPDATA")) {
        Some(base) => base.join(DATA_DIR_NAME)?.join(PIN_TARGET_FILE),
        None => WidePath::from_env("TEMP")?.join(PIN_TEMP_DIR_NAME)?.join(PIN_TARGET_FILE),
    }
}

/// The path in the pin request file as NUL-terminated UTF-16 units (in a byte block).
fn read_pin_target(file: &WidePath) -> Option<Bytes> {
    const CP_UTF8: u32 = 65001;
    const MB_ERR_INVALID_CHARS: u32 = 8;
    // The longest path that Windows knows, in UTF-8.
    const LIMIT: usize = 32_768 * 3;
    let text = file.read(LIMIT)?;
    let path = text.trim_ascii();
    if path.is_empty() {
        return None;
    }
    // UTF-16 never has more units than UTF-8 has bytes. The last unit stays 0.
    let wide = Bytes::zeroed((path.len() + 1) * 2)?;
    let len = path.len() as i32;
    let units =
        unsafe { MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, path.as_ptr(), len, wide.start.cast(), len) };
    (units > 0).then_some(wide)
}

fn handle_taskbar_pin(pinned: bool) -> isize {
    let Some(target_file) = pin_target_file() else {
        return 0;
    };
    let Some(target) = read_pin_target(&target_file) else {
        return 0;
    };
    let target_wide = target.start.cast::<u16>().cast_const();
    unsafe {
        let _ = DeleteFileW(target_file.as_ptr());
        let co_hr = CoInitialize(core::ptr::null_mut());
        let co_initialized = co_hr >= 0;
        let mut modified = false;
        let pidl = ILCreateFromPathW(target_wide);
        if !pidl.is_null() {
            let mut pinned_list_raw: *mut c_void = core::ptr::null_mut();
            let hr = CoCreateInstance(
                &CLSID_TASKBAND_PIN,
                core::ptr::null_mut(),
                1, // CLSCTX_INPROC_SERVER
                &IID_IPINNED_LIST3,
                &mut pinned_list_raw,
            );

            if hr >= 0 && !pinned_list_raw.is_null() {
                let pinned_list = pinned_list_raw as *mut IPinnedList3;
                let (unpin, pin) = if pinned {
                    (core::ptr::null(), pidl as *const c_void)
                } else {
                    (pidl as *const c_void, core::ptr::null())
                };

                let mut modify_hr = ((*(*pinned_list).vtbl).Modify)(
                    pinned_list_raw,
                    unpin,
                    pin,
                    4, // PLMC_EXPLORER
                );
                if modify_hr < 0 {
                    modify_hr = ((*(*pinned_list).vtbl).Modify)(
                        pinned_list_raw,
                        unpin,
                        pin,
                        34, // PLMC_EDGE
                    );
                }
                if modify_hr < 0 {
                    modify_hr = ((*(*pinned_list).vtbl).Modify)(
                        pinned_list_raw,
                        unpin,
                        pin,
                        0x7FFF_FFFF,
                    );
                }
                ((*(*pinned_list).vtbl).Release)(pinned_list_raw);
                modified = modify_hr >= 0;
            }
            ILFree(pidl);
        }
        if co_initialized {
            CoUninitialize();
        }
        if modified {
            return 1;
        }

        // Fallback to ShellExecute verb
        let verb = if pinned { PIN_VERB } else { UNPIN_VERB };
        let mut info = ShellExecuteInfoW {
            cb_size: core::mem::size_of::<ShellExecuteInfoW>() as u32,
            f_mask: 0x0000_0400 | 0x0000_0040 | 0x0000_000C, // SEE_MASK_INVOKEIDLIST
            hwnd: core::ptr::null_mut(),
            verb: verb.as_ptr(),
            file: target_wide,
            parameters: core::ptr::null(),
            directory: core::ptr::null(),
            show: SW_HIDE,
            inst_app: core::ptr::null_mut(),
            id_list: core::ptr::null_mut(),
            class: core::ptr::null(),
            key_class: core::ptr::null_mut(),
            hot_key: 0,
            icon_or_monitor: core::ptr::null_mut(),
            process: core::ptr::null_mut(),
        };
        if ShellExecuteExW(&mut info) != 0 {
            return 1;
        }
        let result = ShellExecuteW(
            core::ptr::null_mut(),
            verb.as_ptr(),
            target_wide,
            core::ptr::null(),
            core::ptr::null(),
            SW_HIDE,
        );
        isize::from(result > 32)
    }
}

unsafe fn observer_window() -> Hwnd {
    // The observer is a hidden top-level tool window so it keeps receiving
    // keyboard INPUTSINK reports while an elevated app has focus. Fall back to
    // the legacy message-only child so an older Prism build sharing this bridge
    // still resolves its observer.
    let top_level = FindWindowW(OBSERVER_CLASS.as_ptr(), core::ptr::null());
    if !top_level.is_null() {
        return top_level;
    }
    FindWindowExW(
        HWND_MESSAGE,
        core::ptr::null_mut(),
        OBSERVER_CLASS.as_ptr(),
        core::ptr::null(),
    )
}

unsafe fn notify_observer(message: u32, event: usize, detail: isize) -> bool {
    let observer = observer_window();
    !observer.is_null() && PostMessageW(observer, message, event, detail) != 0
}

/// Lets Prism's process take the foreground. Call it only while Explorer
/// handles the user's own Win press, Start click or Search key: Explorer
/// holds the foreground permission then, and Windows keeps a grant only
/// until the next input. It is a permission, not an activation: Prism uses it
/// only if it opens the palette, and Windows can still refuse. It does not
/// wait for Prism.
unsafe fn grant_foreground_to_observer(observer: Hwnd) {
    let mut process_id = 0u32;
    if !observer.is_null() && GetWindowThreadProcessId(observer, &mut process_id) != 0 && process_id != 0 {
        let _ = AllowSetForegroundWindow(process_id);
    }
}

/// [`notify_observer`] for a user action that may open the palette: the
/// grant comes first, so it is in place before Prism handles the event.
unsafe fn notify_observer_of_open(message: u32, event: usize) -> bool {
    let observer = observer_window();
    grant_foreground_to_observer(observer);
    !observer.is_null() && PostMessageW(observer, message, event, 0) != 0
}

fn is_start_command(message: &Msg) -> bool {
    message.message == WM_SYSCOMMAND && message.wparam & 0xFFF0 == SC_TASKLIST
}

/// Explorer delivers Win+S / Win+Q as `WM_HOTKEY` with MOD_WIN and VK_S/VK_Q
/// in `lParam` (low word = modifiers, high word = virtual key). Win+Shift+S
/// and other modifier chords keep their native targets.
fn is_search_hotkey(message: &Msg) -> bool {
    if message.message != WM_HOTKEY {
        return false;
    }
    let packed = message.lparam as u32;
    let modifiers = packed & MOD_KEY_MASK;
    let vk = ((packed >> 16) & 0xFFFF) as u16;
    modifiers == MOD_WIN && (vk == VK_S || vk == VK_Q)
}

/// Explorer's own Start hotkeys: bare Win (MOD_WIN, no key) and Ctrl+Esc.
fn is_start_hotkey(message: &Msg) -> bool {
    if message.message != WM_HOTKEY {
        return false;
    }
    let packed = message.lparam as u32;
    let modifiers = packed & MOD_KEY_MASK;
    let vk = ((packed >> 16) & 0xFFFF) as u16;
    (modifiers == MOD_WIN && vk == 0) || (modifiers == MOD_CONTROL && vk == VK_ESCAPE)
}

/// Null the Search hotkey only after Prism was notified. Otherwise Explorer
/// keeps the message and native Search still opens.
fn intercept_search_hotkey(message: &mut Msg, notified: bool) -> bool {
    if !is_search_hotkey(message) {
        return false;
    }
    if notified {
        message.message = WM_NULL;
    }
    notified
}

fn bridge_message_id() -> u32 {
    let known = BRIDGE_MESSAGE_ID.load(Ordering::Relaxed);
    if known != 0 {
        return known;
    }
    // Two threads can both ask: Windows gives them the same id.
    let id = unsafe { RegisterWindowMessageW(BRIDGE_MESSAGE.as_ptr()) };
    BRIDGE_MESSAGE_ID.store(id, Ordering::Relaxed);
    id
}

const MAX_ICON_EDGE: u32 = 4_096;

/// The custom Start icon: width, height, and RGBA pixels. The error is the result of `refresh_icon_window`.
fn load_icon_pixels() -> Result<(u32, u32, Bytes), isize> {
    let limit = ICON_MAGIC.len() + 8 + (MAX_ICON_EDGE * MAX_ICON_EDGE * 4) as usize;
    let file = icon_file().ok_or(-10isize)?.read(limit).ok_or(-11isize)?;
    let rest = file.strip_prefix(ICON_MAGIC).ok_or(-12isize)?;
    let (width, rest) = rest.split_first_chunk::<4>().ok_or(-12isize)?;
    let (height, pixels) = rest.split_first_chunk::<4>().ok_or(-12isize)?;
    let (width, height) = (u32::from_le_bytes(*width), u32::from_le_bytes(*height));
    if width == 0
        || height == 0
        || width > MAX_ICON_EDGE
        || height > MAX_ICON_EDGE
        || pixels.len() != (width * height * 4) as usize
    {
        return Err(-13);
    }
    Ok((width, height, Bytes::copy_of(pixels).ok_or(-14isize)?))
}

unsafe fn ensure_icon_window() -> Hwnd {
    ICON_WINDOW.with(|slot| {
        if *slot == 0 {
            *slot = create_icon_window() as usize;
        }
        *slot as Hwnd
    })
}

unsafe fn create_icon_window() -> Hwnd {
    let owner = FindWindowW(TASKBAR_CLASS.as_ptr(), core::ptr::null());
    if owner.is_null() {
        return core::ptr::null_mut();
    }
    // The overlay is created as an owned popup (WS_POPUP with a parent), so
    // it is a TOP-LEVEL window, not a taskbar child. Every bridge install
    // loads a fresh DLL copy, and each one owns its own overlay; destroy any
    // stale overlay windows left behind by earlier or crashed instances so
    // they can never stack on top of the new glyph.
    let mut after: Hwnd = core::ptr::null_mut();
    for _ in 0..64 {
        let stale = FindWindowExW(
            core::ptr::null_mut(),
            after,
            STATIC_CLASS.as_ptr(),
            ICON_WINDOW_TITLE.as_ptr(),
        );
        if stale.is_null() {
            break;
        }
        let bitmap = SendMessageW(stale, STM_GETIMAGE, IMAGE_BITMAP, 0) as Hbitmap;
        let _ = SendMessageW(stale, STM_SETIMAGE, IMAGE_BITMAP, 0);
        if !bitmap.is_null() {
            let _ = DeleteObject(bitmap);
        }
        if DestroyWindow(stale) == 0 {
            after = stale;
        }
    }
    CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
        STATIC_CLASS.as_ptr(),
        ICON_WINDOW_TITLE.as_ptr(),
        WS_POPUP | SS_BITMAP,
        0,
        0,
        1,
        1,
        owner,
        core::ptr::null_mut(),
        GetModuleHandleW(core::ptr::null()),
        core::ptr::null_mut(),
    )
}

unsafe fn capture_background(rect: Rect) -> Option<Bytes> {
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    let mut frame = Bytes::zeroed(frame_bytes(width, height)?)?;
    let screen = GetDC(core::ptr::null_mut());
    if screen.is_null() {
        return None;
    }
    let memory = CreateCompatibleDC(screen);
    if memory.is_null() {
        let _ = ReleaseDC(core::ptr::null_mut(), screen);
        return None;
    }
    let info = BitmapInfo {
        header: BitmapInfoHeader {
            size: core::mem::size_of::<BitmapInfoHeader>() as u32,
            width,
            height: -height,
            planes: 1,
            bit_count: 32,
            compression: BI_RGB,
            size_image: (width * height * 4) as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = core::ptr::null_mut();
    let bitmap = CreateDIBSection(
        screen,
        &info,
        DIB_RGB_COLORS,
        &mut bits,
        core::ptr::null_mut(),
        0,
    );
    if bitmap.is_null() || bits.is_null() {
        if !bitmap.is_null() {
            let _ = DeleteObject(bitmap);
        }
        let _ = DeleteDC(memory);
        let _ = ReleaseDC(core::ptr::null_mut(), screen);
        return None;
    }
    let previous = SelectObject(memory, bitmap);
    let copied = BitBlt(
        memory,
        0,
        0,
        width,
        height,
        screen,
        rect.left,
        rect.top,
        SRCCOPY | CAPTUREBLT,
    ) != 0;
    if copied {
        core::ptr::copy_nonoverlapping(bits.cast::<u8>(), frame.start, frame.len);
        for pixel in frame.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
        erase_native_glyph(&mut frame, width, height);
    }
    let _ = SelectObject(memory, previous);
    let _ = DeleteObject(bitmap);
    let _ = DeleteDC(memory);
    let _ = ReleaseDC(core::ptr::null_mut(), screen);
    copied.then_some(frame)
}

/// The bytes of a 32 bit frame; `None` for a size that no Start button has.
fn frame_bytes(width: i32, height: i32) -> Option<usize> {
    let edge = |value: i32| usize::try_from(value).ok().filter(|value| (1..=16_384).contains(value));
    Some(edge(width)? * edge(height)? * 4)
}

/// The index of a pixel in a frame `width` pixels wide.
fn at(width: i32, x: i32, y: i32) -> usize {
    (y * width + x) as usize
}

fn erase_native_glyph(frame: &mut [u8], width: i32, height: i32) {
    let pixels = frame.as_chunks_mut::<4>().0;
    let edge = (ICON_TARGET_EDGE + 8).min(width).min(height);
    let left = (width - edge) / 2;
    let top = (height - edge) / 2;
    let right = left + edge;
    let bottom = top + edge;
    for y in top..bottom {
        // Clamped to the row: an edge-wide glyph (button of 33 px or less) has no column -1.
        let left_pixel = pixels.get(at(width, (left - 1).max(0), y)).copied();
        let right_pixel = pixels.get(at(width, right.min(width - 1), y)).copied();
        let (Some(left_pixel), Some(right_pixel)) = (left_pixel, right_pixel) else {
            return;
        };
        for x in left..right {
            let Some(pixel) = pixels.get_mut(at(width, x, y)) else {
                return;
            };
            let offset = (x - left) as u32;
            let span = edge.max(1) as u32;
            for ((channel, from), to) in pixel.iter_mut().zip(left_pixel).zip(right_pixel).take(3) {
                *channel = ((u32::from(from) * (span - offset) + u32::from(to) * offset) / span) as u8;
            }
            pixel[3] = 255;
        }
    }
}

/// `value` rounded half up, as `f32::round` (which is not in `core`) rounds a positive number.
fn round(value: f32) -> u32 {
    let floor = value as u32;
    floor + u32::from(value - floor as f32 >= 0.5)
}

/// Draws the RGBA icon over the center of the BGRA frame.
fn compose_frame(
    frame_width: i32,
    frame_height: i32,
    frame: &mut [u8],
    icon_width: u32,
    icon_height: u32,
    icon: &[u8],
) {
    if icon_width == 0 || icon_height == 0 {
        return;
    }
    // The glyph region is centered and capped, but the source icon may not
    // be square (custom PNGs are pre-pillarboxed, but older or migrated
    // icon files can carry any aspect). Scale the source uniformly into the
    // region and center the result so a non-square source is never
    // stretched - the icon always keeps its own aspect ratio.
    let max_edge = ICON_TARGET_EDGE
        .min(frame_width.saturating_sub(8))
        .min(frame_height.saturating_sub(8))
        .max(1) as u32;
    let scale = (max_edge as f32 / icon_width.max(icon_height) as f32).min(1.0);
    let draw_width = round(icon_width as f32 * scale).max(1);
    let draw_height = round(icon_height as f32 * scale).max(1);
    let left = (frame_width as u32).saturating_sub(draw_width) / 2;
    let top = (frame_height as u32).saturating_sub(draw_height) / 2;
    let pixels = frame.as_chunks_mut::<4>().0;
    let icon = icon.as_chunks::<4>().0;
    for y in 0..draw_height {
        for x in 0..draw_width {
            let source_x = (x * icon_width / draw_width).min(icon_width - 1);
            let source_y = (y * icon_height / draw_height).min(icon_height - 1);
            let source = icon.get((source_y * icon_width + source_x) as usize);
            let target = pixels.get_mut(((top + y) * frame_width as u32 + left + x) as usize);
            let (Some(&[red, green, blue, alpha]), Some(target)) = (source, target) else {
                return;
            };
            let alpha = u32::from(alpha);
            for (channel, value) in target.iter_mut().zip([blue, green, red]) {
                *channel = ((u32::from(value) * alpha + u32::from(*channel) * (255 - alpha)) / 255) as u8;
            }
        }
    }
}

unsafe fn create_bitmap(width: i32, height: i32, pixels: &[u8]) -> Hbitmap {
    let info = BitmapInfo {
        header: BitmapInfoHeader {
            size: core::mem::size_of::<BitmapInfoHeader>() as u32,
            width,
            height: -height,
            planes: 1,
            bit_count: 32,
            compression: BI_RGB,
            size_image: pixels.len() as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = core::ptr::null_mut();
    let bitmap = CreateDIBSection(
        core::ptr::null_mut(),
        &info,
        DIB_RGB_COLORS,
        &mut bits,
        core::ptr::null_mut(),
        0,
    );
    if !bitmap.is_null() && !bits.is_null() {
        core::ptr::copy_nonoverlapping(pixels.as_ptr(), bits.cast::<u8>(), pixels.len());
    }
    bitmap
}

unsafe fn clear_icon_bitmap(window: Hwnd) {
    let previous = SendMessageW(window, STM_SETIMAGE, IMAGE_BITMAP, 0) as Hbitmap;
    if !previous.is_null() {
        let _ = DeleteObject(previous);
    }
    ICON_BITMAP.set(0);
}

unsafe fn refresh_icon_window() -> isize {
    let window = ensure_icon_window();
    if window.is_null() {
        return -1;
    }
    let (icon_width, icon_height, icon) = match load_icon_pixels() {
        Ok(icon) => icon,
        Err(-11) => {
            clear_icon_bitmap(window);
            let _ = ShowWindow(window, SW_HIDE);
            ICON_BACKGROUND.set(None);
            return 0;
        }
        Err(error) => return error,
    };
    if !START_RECT_READY.load(Ordering::Acquire) {
        let _ = ShowWindow(window, SW_HIDE);
        return -2;
    }
    let rect = Rect {
        left: START_RECT_LEFT.load(Ordering::Relaxed),
        top: START_RECT_TOP.load(Ordering::Relaxed),
        right: START_RECT_RIGHT.load(Ordering::Relaxed),
        bottom: START_RECT_BOTTOM.load(Ordering::Relaxed),
    };
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        return -3;
    }
    // Guard against degenerate or mid-transition rects (taskbar animations,
    // stale geometry from a relayout): rendering a square glyph into a
    // badly-proportioned frame squishes or clips it. Keep the previous
    // frame until a sane rect arrives.
    if width < 16 || height < 16 || width * 2 < height || height * 2 < width {
        return -8;
    }
    let _ = ShowWindow(window, SW_HIDE);
    let cached = ICON_BACKGROUND.with(|background| {
        background
            .as_ref()
            .filter(|(cached_width, cached_height, _)| *cached_width == width && *cached_height == height)
            .and_then(|(_, _, pixels)| Bytes::copy_of(pixels))
    });
    let frame = cached.or_else(|| {
        // Wait one vsync frame after hiding so DWM drops the previous glyph before capture.
        Sleep(16);
        let background = capture_background(rect)?;
        ICON_BACKGROUND.set(Bytes::copy_of(&background).map(|copy| (width, height, copy)));
        Some(background)
    });
    let Some(mut frame) = frame else {
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        return -5;
    };
    compose_frame(width, height, &mut frame, icon_width, icon_height, &icon);
    let bitmap = create_bitmap(width, height, &frame);
    if bitmap.is_null() {
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        return -4;
    }
    clear_icon_bitmap(window);
    let _ = SendMessageW(window, STM_SETIMAGE, IMAGE_BITMAP, bitmap as isize);
    // The control shows its own copy of a bitmap with alpha, and `clear_icon_bitmap` frees only what the control
    // has. Without this, each refresh leaked one bitmap into Explorer.
    if SendMessageW(window, STM_GETIMAGE, IMAGE_BITMAP, 0) as Hbitmap != bitmap {
        let _ = DeleteObject(bitmap);
    }
    ICON_BITMAP.set(bitmap as usize);
    let _ = SetWindowPos(
        window,
        HWND_TOPMOST,
        rect.left,
        rect.top,
        width,
        height,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
    let _ = InvalidateRect(window, core::ptr::null(), 0);
    1
}

unsafe fn shutdown_icon_window() {
    ICON_REFRESH_PENDING.store(false, Ordering::Release);
    let window = ICON_WINDOW.with(|slot| *slot as Hwnd);
    if !window.is_null() {
        clear_icon_bitmap(window);
        let _ = ShowWindow(window, SW_HIDE);
        let _ = SendMessageW(window, WM_CLOSE, 0, 0);
        let _ = DestroyWindow(window);
    }
    ICON_WINDOW.set(0);
    ICON_BACKGROUND.set(None);
}

fn point_is_in_start_button(point: &Point) -> bool {
    START_RECT_READY.load(Ordering::Acquire)
        && point.x >= START_RECT_LEFT.load(Ordering::Relaxed)
        && point.x < START_RECT_RIGHT.load(Ordering::Relaxed)
        && point.y >= START_RECT_TOP.load(Ordering::Relaxed)
        && point.y < START_RECT_BOTTOM.load(Ordering::Relaxed)
}

fn point_is_in_search_button(point: &Point) -> bool {
    SEARCH_RECT_READY.load(Ordering::Acquire)
        && point.x >= SEARCH_RECT_LEFT.load(Ordering::Relaxed)
        && point.x < SEARCH_RECT_RIGHT.load(Ordering::Relaxed)
        && point.y >= SEARCH_RECT_TOP.load(Ordering::Relaxed)
        && point.y < SEARCH_RECT_BOTTOM.load(Ordering::Relaxed)
}

fn has_active_icon() -> bool {
    ICON_BITMAP.with(|bitmap| *bitmap != 0)
}

unsafe fn notify_start_click(message: u32, point: &Point) -> bool {
    let observer = observer_window();
    grant_foreground_to_observer(observer);
    !observer.is_null()
        && PostMessageW(
            observer,
            message,
            EVENT_TASKBAR_START_CLICK_X,
            point.x as isize,
        ) != 0
        && PostMessageW(
            observer,
            message,
            EVENT_TASKBAR_START_CLICK_Y,
            point.y as isize,
        ) != 0
}

/// A centered taskbar moves the Start button each time a taskbar button comes
/// or goes. Prism re-reads the rect when the pointer is over the taskbar, so
/// the rect is current before the click lands.
fn taskbar_pointer_report_due(now_ms: u32, last_ms: u32) -> bool {
    now_ms.wrapping_sub(last_ms) >= TASKBAR_POINTER_INTERVAL_MS
}

unsafe fn report_taskbar_pointer(message: u32) {
    let now = GetTickCount();
    let last = LAST_TASKBAR_POINTER_MS.load(Ordering::Relaxed);
    if taskbar_pointer_report_due(now, last)
        && LAST_TASKBAR_POINTER_MS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        let _ = notify_observer(message, EVENT_TASKBAR_POINTER, 0);
    }
}

/// Explorer invokes this callback in the thread that owns its Start command.
/// It touches only queued messages and never receives or synthesizes keyboard input.
#[no_mangle]
pub unsafe extern "system" fn PrismShellGetMessageHook(
    code: i32,
    wparam: usize,
    lparam: isize,
) -> isize {
    if code >= HC_ACTION && wparam != 0 && lparam != 0 {
        let message_id = bridge_message_id();
        let message = &mut *(lparam as *mut Msg);

        let control = message.wparam & u32::MAX as usize;
        if message.message == message_id {
            match control {
                CONTROL_DISABLE_WIN_HOTKEY => {
                    let mut disabled = false;
                    for id in 0..=16 {
                        if UnregisterHotKey(core::ptr::null_mut(), id) != 0 {
                            disabled = true;
                        }
                    }
                    START_HOTKEYS_RELEASED.store(true, Ordering::Release);
                    let _ = notify_observer(message_id, EVENT_HOTKEY_DISABLED, disabled as isize);
                    message.message = WM_NULL;
                }
                CONTROL_START_RECT_LEFT => {
                    START_RECT_READY.store(false, Ordering::Release);
                    ICON_BACKGROUND.set(None);
                    START_RECT_LEFT.store(message.lparam as i32, Ordering::Relaxed);
                    message.message = WM_NULL;
                }
                CONTROL_START_RECT_TOP => {
                    START_RECT_TOP.store(message.lparam as i32, Ordering::Relaxed);
                    message.message = WM_NULL;
                }
                CONTROL_START_RECT_RIGHT => {
                    START_RECT_RIGHT.store(message.lparam as i32, Ordering::Relaxed);
                    message.message = WM_NULL;
                }
                CONTROL_START_RECT_BOTTOM => {
                    START_RECT_BOTTOM.store(message.lparam as i32, Ordering::Relaxed);
                    let valid = START_RECT_RIGHT.load(Ordering::Relaxed)
                        > START_RECT_LEFT.load(Ordering::Relaxed)
                        && START_RECT_BOTTOM.load(Ordering::Relaxed)
                            > START_RECT_TOP.load(Ordering::Relaxed);
                    START_RECT_READY.store(valid, Ordering::Release);
                    let _ =
                        notify_observer(message_id, EVENT_START_RECT_CONFIGURED, valid as isize);
                    // The Start button moved or resized: re-render the glyph
                    // at its new position immediately. Waiting for the next
                    // icon change leaves the overlay stranded at the stale
                    // rect, and a later capture could include the stranded
                    // glyph when the old and new rects overlap.
                    if valid && has_active_icon() {
                        let _ = refresh_icon_window();
                    }
                    message.message = WM_NULL;
                }
                CONTROL_START_ICON_REFRESH => {
                    ICON_REFRESH_PENDING.store(false, Ordering::Release);
                    let _ = refresh_icon_window();
                    message.message = WM_NULL;
                }
                CONTROL_START_ICON_SHUTDOWN => {
                    shutdown_icon_window();
                    let _ = notify_observer(message_id, EVENT_START_ICON_SHUTDOWN, 1);
                    message.message = WM_NULL;
                }
                CONTROL_SEARCH_RECT_LEFT => {
                    SEARCH_RECT_READY.store(false, Ordering::Release);
                    SEARCH_RECT_LEFT.store(message.lparam as i32, Ordering::Relaxed);
                    message.message = WM_NULL;
                }
                CONTROL_SEARCH_RECT_TOP => {
                    SEARCH_RECT_TOP.store(message.lparam as i32, Ordering::Relaxed);
                    message.message = WM_NULL;
                }
                CONTROL_SEARCH_RECT_RIGHT => {
                    SEARCH_RECT_RIGHT.store(message.lparam as i32, Ordering::Relaxed);
                    message.message = WM_NULL;
                }
                CONTROL_SEARCH_RECT_BOTTOM => {
                    SEARCH_RECT_BOTTOM.store(message.lparam as i32, Ordering::Relaxed);
                    let valid = SEARCH_RECT_RIGHT.load(Ordering::Relaxed)
                        > SEARCH_RECT_LEFT.load(Ordering::Relaxed)
                        && SEARCH_RECT_BOTTOM.load(Ordering::Relaxed)
                            > SEARCH_RECT_TOP.load(Ordering::Relaxed);
                    SEARCH_RECT_READY.store(valid, Ordering::Release);
                    let _ =
                        notify_observer(message_id, EVENT_SEARCH_RECT_CONFIGURED, valid as isize);
                    message.message = WM_NULL;
                }
                CONTROL_TASKBAR_PIN => {
                    let result = handle_taskbar_pin(true);
                    let _ = notify_observer(message_id, EVENT_TASKBAR_PIN_COMPLETED, result);
                    message.message = WM_NULL;
                }
                CONTROL_TASKBAR_UNPIN => {
                    let result = handle_taskbar_pin(false);
                    let _ = notify_observer(message_id, EVENT_TASKBAR_PIN_COMPLETED, result);
                    message.message = WM_NULL;
                }
                CONTROL_FOREGROUND_WINDOW => {
                    // Runs inside Explorer, the shell that just handled the Win
                    // key, so Explorer may still hold foreground-activation
                    // permission. This is the closest cheap analogue to
                    // Open-Shell hosting its Start menu as an Explorer window.
                    let target = message.lparam as Hwnd;
                    let mut process_id = 0u32;
                    GetWindowThreadProcessId(target, &mut process_id);
                    // A request that arrives after the palette closed again
                    // must not activate the hidden window: it only grants.
                    if !target.is_null() && process_id != 0 && IsWindowVisible(target) == 0 {
                        let _ = AllowSetForegroundWindow(process_id);
                    } else if !target.is_null() && process_id != 0 {
                        // Windows ignores a topmost request from a process that
                        // does not hold the foreground; Explorer's is accepted.
                        // Without it a palette opened in the background could
                        // open under other windows. Asynchronous: a busy Prism
                        // must never block Explorer's taskbar thread.
                        let _ = SetWindowPos(
                            target,
                            HWND_TOPMOST,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                        );
                        let _ = AllowSetForegroundWindow(process_id);
                        let _ = SetForegroundWindow(target);
                    }
                    message.message = WM_NULL;
                }
                _ => {}
            }
        } else if is_start_command(message) && !observer_window().is_null() {
            // A bare Win press or Ctrl+Esc reaches the shell as SC_TASKLIST.
            // Start-button clicks are consumed by the mouse hook and never get
            // here. Forward the keyboard path so Prism can toggle even when
            // raw input is blocked by an elevated foreground window (UIPI);
            // the app de-duplicates it against the raw observer.
            let _ = notify_observer_of_open(message_id, EVENT_SHELL_START_COMMAND);
            message.message = WM_NULL;
        } else if START_HOTKEYS_RELEASED.load(Ordering::Acquire)
            && is_start_hotkey(message)
            && !observer_window().is_null()
        {
            // Explorer registered its Start hotkey again (it re-initialized its
            // shell hotkeys). This message runs on the registering thread:
            // release the hotkey for the window that owns it, and give the
            // press to Prism. Explorer keeps it if Prism cannot take it.
            let _ = UnregisterHotKey(message.hwnd, message.wparam as i32);
            if notify_observer_of_open(message_id, EVENT_SHELL_START_COMMAND) {
                message.message = WM_NULL;
            }
        } else if is_search_hotkey(message) {
            // Win+S / Win+Q consumed only after Prism was notified.
            let _ = intercept_search_hotkey(
                message,
                notify_observer_of_open(message_id, EVENT_SHELL_SEARCH_COMMAND),
            );
        } else if message.message == WM_SETTINGCHANGE && has_active_icon() {
            // Wallpaper, theme, or layout changes behind the Start button
            // invalidate the cached capture. Coalesce into a posted refresh so
            // Explorer's WM_SETTINGCHANGE processing never blocks on a capture.
            ICON_BACKGROUND.set(None);
            if !ICON_REFRESH_PENDING.swap(true, Ordering::AcqRel) {
                let _ = PostMessageW(message.hwnd, message_id, CONTROL_START_ICON_REFRESH, 0);
            }
        }
    }

    CallNextHookEx(core::ptr::null_mut(), code, wparam, lparam)
}

/// Explorer invokes this callback before taskbar mouse messages reach the
/// Start button. The configured rectangle is semantic UIA/child-window data
/// supplied by Prism; the hook never discovers controls by caption.
#[no_mangle]
pub unsafe extern "system" fn PrismShellMouseHook(
    code: i32,
    wparam: usize,
    lparam: isize,
) -> isize {
    if code >= HC_ACTION && lparam != 0 {
        let mouse = &*(lparam as *const MouseHookStruct);
        let in_target =
            point_is_in_start_button(&mouse.point) || point_is_in_search_button(&mouse.point);
        if wparam == WM_LBUTTONDOWN {
            let capture = in_target && !observer_window().is_null();
            START_PRESS_CAPTURED.store(capture, Ordering::Release);
            if capture {
                return 1;
            }
        } else if wparam == WM_LBUTTONUP && START_PRESS_CAPTURED.swap(false, Ordering::AcqRel) {
            if in_target {
                let _ = notify_start_click(bridge_message_id(), &mouse.point);
            }
            // The matching down was consumed, so always consume its up as well,
            // also when a rect update arrived between the two.
            return 1;
        }
        report_taskbar_pointer(bridge_message_id());
    }

    CallNextHookEx(core::ptr::null_mut(), code, wparam, lparam)
}
