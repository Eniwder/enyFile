//! Test stand-in for Explorer, used only by the smoke test.
//!   paste <folder>             invoke the Shell's own "paste" verb on a folder
//!   copy|cut <file> <ready>    put the Shell's own data object on the clipboard, write <ready>,
//!                              keep it alive; `cut` exits 0 once the target reports Paste Succeeded
use std::{
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        System::{
            Com::*,
            DataExchange::{GetClipboardSequenceNumber, RegisterClipboardFormatW},
            Memory::*,
            Ole::*,
        },
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{PCSTR, PCWSTR, w},
};

fn pump(until: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < until {
        // SAFETY: The loop translates and dispatches only messages retrieved into its own initialized MSG.
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}
fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}
fn etc(cf: u32) -> FORMATETC {
    FORMATETC {
        cfFormat: cf as u16,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    }
}
fn dword(data: &IDataObject, cf: u32) -> Option<u32> {
    // SAFETY: The object lives on this STA. The union tag and locked allocation size are checked before reading.
    unsafe {
        let mut medium = data.GetData(&etc(cf)).ok()?;
        let value = if medium.tymed == TYMED_HGLOBAL.0 as u32 {
            let h = medium.u.hGlobal;
            let ptr = GlobalLock(h);
            let value = (!ptr.is_null() && GlobalSize(h) >= 4)
                .then(|| u32::from_le_bytes(*ptr.cast::<[u8; 4]>()));
            if !ptr.is_null() {
                let _ = GlobalUnlock(h);
            }
            value
        } else {
            None
        };
        ReleaseStgMedium(&mut medium);
        value
    }
}

fn main() -> windows::core::Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: the local guard stays on the thread that initialized OLE.
            unsafe { OleUninitialize() };
        }
    }
    // SAFETY: no reserved parameter. Success is balanced by the local guard.
    unsafe { OleInitialize(None)? };
    let apartment = Apartment;
    let mode = args[0].to_string_lossy().into_owned();
    // SAFETY: The probe owns this STA, supplies live terminated paths, and initializes the Shell argument structs with their ABI sizes.
    let code = unsafe {
        match mode.as_str() {
            "paste" => {
                let path = wide(&args[1]);
                let folder: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
                let menu: IContextMenu = folder.BindToHandler(None, &BHID_SFUIObject)?;
                let popup = CreatePopupMenu()?;
                menu.QueryContextMenu(popup, 0, 1, 0x7fff, CMF_NORMAL)
                    .ok()?;
                let info = CMINVOKECOMMANDINFO {
                    cbSize: std::mem::size_of::<CMINVOKECOMMANDINFO>() as u32,
                    fMask: SEE_MASK_FLAG_NO_UI, // same bit as CMIC_MASK_FLAG_NO_UI
                    lpVerb: PCSTR(c"paste".as_ptr().cast()),
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                menu.InvokeCommand(&info)?;
                let _ = DestroyMenu(popup);
                // The Shell may finish the copy asynchronously on this STA.
                pump(Duration::from_secs(3), || false);
                0
            }
            "copy" | "cut" => {
                let path = wide(&args[1]);
                let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
                let data: IDataObject = item.BindToHandler(None, &BHID_DataObject)?;
                let effect: u32 = if mode == "cut" { 2 } else { 5 };
                let h = GlobalAlloc(GMEM_MOVEABLE, 4)?;
                let ptr = GlobalLock(h);
                if ptr.is_null() {
                    let _ = windows::Win32::Foundation::GlobalFree(Some(h));
                    return Err(windows::core::Error::from_thread());
                }
                *ptr.cast::<[u8; 4]>() = effect.to_le_bytes();
                let _ = GlobalUnlock(h);
                let medium = STGMEDIUM {
                    tymed: TYMED_HGLOBAL.0 as u32,
                    u: STGMEDIUM_0 { hGlobal: h },
                    pUnkForRelease: std::mem::ManuallyDrop::new(None),
                };
                if let Err(error) = data.SetData(
                    &etc(RegisterClipboardFormatW(w!("Preferred DropEffect"))),
                    &medium,
                    true,
                ) {
                    let _ = windows::Win32::Foundation::GlobalFree(Some(h));
                    return Err(error);
                }
                OleSetClipboard(&data)?;
                let sequence = GetClipboardSequenceNumber();
                std::fs::write(&args[2], b"ready").unwrap();
                let succeeded = RegisterClipboardFormatW(w!("Paste Succeeded"));
                let reported = pump(Duration::from_secs(30), || {
                    dword(&data, succeeded) == Some(2)
                });
                // Let the target finish its own clipboard handling before we exit.
                pump(Duration::from_millis(1500), || false);
                if GetClipboardSequenceNumber() == sequence {
                    let _ = OleFlushClipboard();
                }
                if reported { 0 } else { 3 }
            }
            _ => 2,
        }
    };
    drop(apartment);
    std::process::exit(code);
}
