//! Native Windows drag-and-drop support for dragging files (such as pictures)
//! out of Prism into external applications (Discord, Explorer, Photoshop, etc.).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{implement, Interface, BOOL, HRESULT, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, POINT, SIZE, S_OK,
};
use windows::Win32::Graphics::Gdi::{DeleteObject, GetObjectW, BITMAP, HBITMAP};
use windows::Win32::System::Com::{CoCreateInstance, IDataObject, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Ole::{
    DoDragDrop, IDropSource, IDropSource_Impl, OleInitialize, DROPEFFECT, DROPEFFECT_COPY,
    DROPEFFECT_LINK,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{
    BHID_DataObject, IDragSourceHelper, ILCreateFromPathW, ILFree, IShellItem,
    IShellItemImageFactory, SHCreateItemFromParsingName, SHCreateShellItemArrayFromIDLists,
    SHDRAGIMAGE, SIIGBF_BIGGERSIZEOK, SIIGBF_RESIZETOFIT,
};

#[implement(IDropSource)]
struct DropSource(());

#[allow(non_snake_case)]
impl IDropSource_Impl for DropSource_Impl {
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool() {
            DRAGDROP_S_CANCEL
        } else if (grfkeystate & MK_LBUTTON) == MODIFIERKEYS_FLAGS(0) {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

pub static DRAG_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

pub fn is_dragging() -> bool {
    DRAG_IN_PROGRESS.load(Ordering::Acquire)
}

struct OleGuard;

impl OleGuard {
    fn enter() -> Result<Self, String> {
        unsafe { OleInitialize(None) }
            .map(|()| Self)
            .map_err(|e| format!("Failed to initialize OLE for drag: {e}"))
    }
}

impl Drop for OleGuard {
    fn drop(&mut self) {
        unsafe {
            windows::Win32::System::Ole::OleUninitialize();
        }
    }
}

/// Builds a shell `IDataObject` for `paths`. The caller must already have an
/// initialized STA/OLE apartment on the current thread (e.g., `drag_files` or GPUI's UI thread).
pub fn get_file_data_object(paths: &[PathBuf]) -> Result<IDataObject, String> {
    if paths.is_empty() {
        return Err("No file paths provided for drag".to_string());
    }

    for path in paths {
        if !path.exists() {
            return Err(format!("{} does not exist", path.display()));
        }
    }

    unsafe {
        if paths.len() == 1 {
            let wide = crate::win32::wide_path(&paths[0]);
            let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)
                .map_err(|e| {
                    format!(
                        "Failed to create shell item for {}: {e}",
                        paths[0].display()
                    )
                })?;
            let data_object: IDataObject = item
                .BindToHandler(None, &BHID_DataObject)
                .map_err(|e| format!("Failed to obtain IDataObject from shell item: {e}"))?;
            return Ok(data_object);
        }

        let mut pidls = Vec::with_capacity(paths.len());
        for path in paths {
            let wide = crate::win32::wide_path(path);
            let pidl = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
            if pidl.is_null() {
                for p in &pidls {
                    ILFree(Some(*p));
                }
                return Err(format!(
                    "Failed to resolve shell ID list for {}",
                    path.display()
                ));
            }
            pidls.push(pidl);
        }

        let array_res = SHCreateShellItemArrayFromIDLists(&pidls);

        for pidl in pidls {
            ILFree(Some(pidl));
        }

        let array = array_res.map_err(|e| format!("Failed to create shell item array: {e}"))?;
        let data_object: IDataObject = array
            .BindToHandler(None, &BHID_DataObject)
            .map_err(|e| format!("Failed to obtain IDataObject from shell item array: {e}"))?;
        Ok(data_object)
    }
}

const CLSID_DRAG_DROP_HELPER: windows::core::GUID =
    windows::core::GUID::from_u128(0x4657278a_411b_11d2_839a_00c04fd918d0);

fn attach_drag_image(data_object: &IDataObject, paths: &[PathBuf]) {
    let Some(first_path) = paths.first() else {
        return;
    };
    let wide_path = crate::win32::wide_path(first_path);
    let shell_item: IShellItem =
        match unsafe { SHCreateItemFromParsingName(PCWSTR(wide_path.as_ptr()), None) } {
            Ok(item) => item,
            Err(_) => return,
        };

    let Ok(factory): Result<IShellItemImageFactory, _> = shell_item.cast() else {
        return;
    };

    let target_size = SIZE { cx: 96, cy: 96 };
    let hbitmap: HBITMAP =
        match unsafe { factory.GetImage(target_size, SIIGBF_BIGGERSIZEOK | SIIGBF_RESIZETOFIT) } {
            Ok(h) => h,
            Err(_) => return,
        };

    let mut bm = BITMAP::default();
    let bm_size = std::mem::size_of::<BITMAP>() as i32;
    let actual_size =
        if unsafe { GetObjectW(hbitmap.into(), bm_size, Some(&mut bm as *mut _ as *mut _)) }
            == bm_size
        {
            SIZE {
                cx: bm.bmWidth,
                cy: bm.bmHeight,
            }
        } else {
            target_size
        };

    let helper: IDragSourceHelper =
        match unsafe { CoCreateInstance(&CLSID_DRAG_DROP_HELPER, None, CLSCTX_INPROC_SERVER) } {
            Ok(h) => h,
            Err(_) => {
                unsafe {
                    let _ = DeleteObject(hbitmap.into());
                }
                return;
            }
        };

    let offset = POINT {
        x: actual_size.cx / 2,
        y: actual_size.cy / 2,
    };

    let shdragimage = SHDRAGIMAGE {
        sizeDragImage: actual_size,
        ptOffset: offset,
        hbmpDragImage: hbitmap,
        crColorKey: COLORREF(0),
    };

    let result = unsafe { helper.InitializeFromBitmap(&shdragimage, Some(data_object)) };
    if result.is_err() {
        unsafe {
            let _ = DeleteObject(hbitmap.into());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragResult {
    Dropped,
    Cancelled,
}

/// Executes a native Windows OLE drag-and-drop operation for the given file paths.
/// Blocks until the user either drops the files on a target application or cancels.
pub fn drag_files(paths: &[PathBuf]) -> Result<DragResult, String> {
    if DRAG_IN_PROGRESS.swap(true, Ordering::AcqRel) {
        return Ok(DragResult::Cancelled);
    }
    struct DragGuard;
    impl Drop for DragGuard {
        fn drop(&mut self) {
            DRAG_IN_PROGRESS.store(false, Ordering::Release);
        }
    }
    let _guard = DragGuard;

    let _ole = OleGuard::enter()?;
    let data_object = get_file_data_object(paths)?;
    attach_drag_image(&data_object, paths);
    let drop_source: IDropSource = DropSource(()).into();

    unsafe {
        let mut effect = DROPEFFECT::default();
        let hr = DoDragDrop(
            &data_object,
            &drop_source,
            DROPEFFECT_COPY | DROPEFFECT_LINK,
            &mut effect,
        );
        if hr == DRAGDROP_S_DROP {
            Ok(DragResult::Dropped)
        } else if hr == DRAGDROP_S_CANCEL || hr == S_OK {
            Ok(DragResult::Cancelled)
        } else {
            Err(format!("DoDragDrop failed: {hr:?}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::{CF_HDROP, ReleaseStgMedium};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    #[test]
    fn file_data_object_exposes_valid_hdrop_and_drag_image() {
        let _ole = OleGuard::enter().expect("OLE init");
        let path = std::env::current_exe().expect("current exe");
        let data = get_file_data_object(std::slice::from_ref(&path)).expect("data object");
        attach_drag_image(&data, std::slice::from_ref(&path));
        let fmt = FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        unsafe {
            assert_eq!(data.QueryGetData(&fmt), S_OK);
            let mut medium = data.GetData(&fmt).expect("CF_HDROP medium");
            assert_eq!(medium.tymed, TYMED_HGLOBAL.0 as u32);
            let hdrop = HDROP(medium.u.hGlobal.0);
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            assert_eq!(count, 1);
            let len = DragQueryFileW(hdrop, 0, None) as usize;
            let mut buf = vec![0u16; len + 1];
            assert_eq!(DragQueryFileW(hdrop, 0, Some(&mut buf)) as usize, len);
            let got = String::from_utf16_lossy(&buf[..len]);
            assert!(got.eq_ignore_ascii_case(&path.to_string_lossy()));
            ReleaseStgMedium(&mut medium);
        }
    }
}
