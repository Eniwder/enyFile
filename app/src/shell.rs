//! Windows integration. Clipboard writes run on the UI thread (memory only, no I/O);
//! everything that touches the file system or another process runs on its own STA thread.
#[cfg(test)]
mod clipboard_tests;
use std::{
    collections::HashSet,
    ffi::OsString,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::*,
        Storage::FileSystem::*,
        System::{Com::*, DataExchange::*, Memory::*, Ole::*, Threading::*},
        UI::{Shell::*, WindowsAndMessaging::SW_SHOWNORMAL},
    },
    core::{HRESULT, Interface, PCWSTR, w},
};

/// DLLs loaded by name come from System32 only, not from the exe's folder (often Downloads,
/// where a planted DLL would run as us) or the working folder. Shell extensions still find
/// their own DLLs: COM loads them by full path with the altered search order.
/// The exe's static imports are covered by /DEPENDENTLOADFLAG (build.rs).
pub fn harden_dll_search() {
    use windows::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
    };
    // SAFETY: This startup call takes only search flags and does not borrow process memory.
    let _ = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
}
/// System32, for starting Windows' own programs by full path: a bare name is looked up in
/// the exe's folder first.
pub fn system_dir() -> PathBuf {
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buffer = [0u16; 260];
    // SAFETY: The mutable slice supplies the writable buffer and its capacity.
    let len = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if len == 0 || len >= buffer.len() {
        return PathBuf::from(r"C:\Windows\System32");
    }
    PathBuf::from(OsString::from_wide(&buffer[..len]))
}

/// OLE (not plain COM) is required for the OLE clipboard; each worker thread owns one.
pub struct Apartment(std::marker::PhantomData<std::rc::Rc<()>>);
impl Apartment {
    pub fn new() -> Result<Self, String> {
        // SAFETY: no reserved parameter; only successful initialization owns an uninit.
        unsafe { OleInitialize(None) }.map_err(|e| e.to_string())?;
        // OLE must be uninitialized on this thread; Rc's marker prevents Send and Sync.
        Ok(Self(std::marker::PhantomData))
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: this guard cannot cross threads and balances one successful OleInitialize.
        unsafe { OleUninitialize() };
    }
}

/// The OS path form the Shell understands: strips the `\\?\` prefix `canonicalize` adds.
pub fn shell_path(path: &Path) -> PathBuf {
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    let prefix: Vec<u16> = r"\\?\".encode_utf16().collect();
    if !wide.starts_with(&prefix) {
        return path.to_path_buf();
    }
    let unc: Vec<u16> = r"UNC\".encode_utf16().collect();
    if wide[4..].starts_with(&unc) {
        let mut out = vec![92, 92];
        out.extend_from_slice(&wide[8..]);
        return PathBuf::from(OsString::from_wide(&out));
    }
    PathBuf::from(OsString::from_wide(&wide[4..]))
}
/// Extract a WSL distribution without opening the UNC path (which could start it).
pub fn wsl_distribution(path: &Path) -> Option<String> {
    let text = shell_path(path).to_string_lossy().replace('/', "\\");
    let mut parts = text.strip_prefix(r"\\")?.split('\\');
    let server = parts.next()?;
    if !server.eq_ignore_ascii_case("wsl$") && !server.eq_ignore_ascii_case("wsl.localhost") {
        return None;
    }
    parts
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}
fn running_wsl_names(bytes: &[u8]) -> Result<Vec<String>, String> {
    let text = if bytes.starts_with(&[0xff, 0xfe]) || bytes.contains(&0) {
        if !bytes.len().is_multiple_of(2) {
            return Err("WSL状態の文字コードが不正です".into());
        }
        let wide: Vec<_> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        String::from_utf16(&wide).map_err(|e| e.to_string())?
    } else {
        String::from_utf8(bytes.to_vec()).map_err(|e| e.to_string())?
    };
    Ok(text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect())
}
/// Worker threads only. Listing running distributions does not access their filesystems.
/// Unknown state fails closed: automatic updates must not start a stopped distribution.
pub fn wsl_running(path: &Path) -> Result<bool, String> {
    use std::{
        io::Read,
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };
    let Some(distribution) = wsl_distribution(path) else {
        return Ok(true);
    };
    let mut child = Command::new(system_dir().join("wsl.exe"))
        .args(["--list", "--running", "--quiet"])
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if started.elapsed() < Duration::from_secs(5) => {
                std::thread::sleep(Duration::from_millis(20))
            }
            result => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(match result {
                    Err(e) => e.to_string(),
                    _ => "WSL状態の確認がタイムアウトしました".into(),
                });
            }
        }
    };
    let bytes = reader
        .join()
        .map_err(|_| "WSL状態の読み取りに失敗しました".to_string())?
        .map_err(|e| e.to_string())?;
    if !status?.success() {
        return Err("WSL状態を確認できませんでした".into());
    }
    Ok(running_wsl_names(&bytes)?
        .iter()
        .any(|name| name.eq_ignore_ascii_case(&distribution)))
}
/// [`shell_path`] for paths handed to the Shell or Win32. Refused when dropping `\\?\` makes
/// Win32 normalization point elsewhere (`victim.` becomes `victim`, `nul.txt` a device):
/// failing is better than touching a different file.
pub fn os_path(path: &Path) -> Result<PathBuf, String> {
    let plain = shell_path(path);
    if plain.as_os_str() != path.as_os_str() {
        use std::path::{Component, Prefix};
        if !path.is_absolute()
            || !matches!(
                    path.components().next(),
                Some(Component::Prefix(prefix))
                    if matches!(prefix.kind(), Prefix::VerbatimDisk(_) | Prefix::VerbatimUNC(..))
            )
        {
            return Err(format!(
                "Windows の通常のパスに変換できません: {}",
                path.display()
            ));
        }
        let odd = path.components().find_map(|c| match c {
            std::path::Component::Normal(name) => {
                win32_alters(&name.to_string_lossy()).then_some(name)
            }
            std::path::Component::CurDir | std::path::Component::ParentDir => Some(c.as_os_str()),
            _ => None,
        });
        if let Some(name) = odd {
            return Err(format!(
                "Windows の通常のパスでは扱えない名前です: {}",
                name.to_string_lossy()
            ));
        }
    }
    Ok(plain)
}
/// Win32 strips trailing dots and spaces, and maps reserved device names even with an extension.
fn win32_alters(name: &str) -> bool {
    name.ends_with(['.', ' ']) || is_device_name(name)
}

pub(super) fn is_device_name(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_uppercase();
    let numbered = |prefix: &str| {
        base.strip_prefix(prefix).is_some_and(|n| {
            let mut chars = n.chars();
            matches!(
                (chars.next(), chars.next()),
                (Some('0'..='9' | '¹' | '²' | '³'), None)
            )
        })
    };
    matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered("COM")
        || numbered("LPT")
}
fn wide(path: &Path) -> Result<Vec<u16>, String> {
    Ok(os_path(path)?
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect())
}
/// The `\\?\` form, for Win32 calls on paths that may exceed MAX_PATH (the manifest's
/// long-path awareness only counts where the system enables it). A plain path is normalized
/// first, as Win32 would.
pub(super) fn verbatim(path: &Path) -> PathBuf {
    let text: Vec<u16> = path.as_os_str().encode_wide().collect();
    if text.starts_with(&r"\\?\".encode_utf16().collect::<Vec<_>>()) {
        return path.to_path_buf();
    }
    let full: Vec<u16> = std::path::absolute(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .as_os_str()
        .encode_wide()
        .collect();
    let out: Vec<u16> = match full.strip_prefix(&[92, 92][..]) {
        Some(unc) => r"\\?\UNC\"
            .encode_utf16()
            .chain(unc.iter().copied())
            .collect(),
        None => r"\\?\".encode_utf16().chain(full).collect(),
    };
    PathBuf::from(OsString::from_wide(&out))
}
#[derive(Clone, Copy)]
enum ClipboardFormat {
    PreferredDropEffect,
    PerformedDropEffect,
    PasteSucceeded,
    ShellIdList,
}
impl ClipboardFormat {
    fn id(self) -> u32 {
        let name = match self {
            Self::PreferredDropEffect => w!("Preferred DropEffect"),
            Self::PerformedDropEffect => w!("Performed DropEffect"),
            Self::PasteSucceeded => w!("Paste Succeeded"),
            Self::ShellIdList => w!("Shell IDList Array"),
        };
        // SAFETY: each name is static NUL-terminated UTF-16 from w!.
        unsafe { RegisterClipboardFormatW(name) }
    }
}
fn preferred_effect() -> u32 {
    ClipboardFormat::PreferredDropEffect.id()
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
struct GlobalMemory {
    handle: HGLOBAL,
}
impl GlobalMemory {
    fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        // SAFETY: no borrowed pointers are passed to GlobalAlloc. The guard
        // owns the allocation even if locking fails.
        let handle =
            unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }.map_err(|e| e.to_string())?;
        let memory = Self { handle };
        // SAFETY: memory owns this live, movable allocation.
        let ptr = unsafe { GlobalLock(memory.handle) };
        if ptr.is_null() {
            return Err("GlobalLock failed".into());
        }
        // SAFETY: the successful lock supplies at least bytes.len() writable
        // bytes in an allocation separate from the input slice.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            let _ = GlobalUnlock(memory.handle);
        }
        Ok(memory)
    }

    fn into_raw(self) -> HGLOBAL {
        let handle = self.handle;
        std::mem::forget(self);
        handle
    }
}
impl Drop for GlobalMemory {
    fn drop(&mut self) {
        // SAFETY: the guard still owns this allocation and holds no locks.
        let _ = unsafe { GlobalFree(Some(self.handle)) };
    }
}

/// DROPFILES header (pFiles=20, fWide=1) followed by double-NUL-terminated UTF-16 paths.
pub fn hdrop_bytes(paths: &[PathBuf]) -> Result<Vec<u8>, String> {
    let mut bytes = vec![0u8; 20];
    bytes[..4].copy_from_slice(&20u32.to_le_bytes());
    bytes[16..20].copy_from_slice(&1u32.to_le_bytes());
    for path in paths {
        for unit in os_path(path)?.as_os_str().encode_wide() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&[0, 0]);
    }
    bytes.extend_from_slice(&[0, 0]);
    Ok(bytes)
}

struct Clipboard(std::marker::PhantomData<std::rc::Rc<()>>);
impl Clipboard {
    fn render_file_drop(&self) -> bool {
        // SAFETY: This thread holds the open clipboard guard. The returned handle is neither read nor retained.
        unsafe { GetClipboardData(CF_HDROP.0 as u32).is_ok() }
    }

    fn matches_cut_sequence(&self, sequence: u32) -> bool {
        // A replacement can defer its sequence change until its file drop is rendered.
        clipboard_sequence() == sequence
            && self.render_file_drop()
            && clipboard_sequence() == sequence
    }

    /// Another process may hold the clipboard for a moment; retry briefly instead of failing.
    fn open(owner: Option<HWND>, attempts: u32) -> Result<Self, String> {
        for attempt in 0..attempts {
            // SAFETY: The caller supplies a window handle by value, or None for an unowned open.
            if unsafe { OpenClipboard(owner) }.is_ok() {
                return Ok(Self(std::marker::PhantomData));
            }
            if attempt + 1 < attempts {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Err("クリップボードを開けません（他のアプリが使用中）".into())
    }
    fn empty(&self) -> windows::core::Result<()> {
        // SAFETY: this guard represents an open clipboard on the current thread.
        unsafe { EmptyClipboard() }
    }

    fn put(&self, cf: u32, bytes: &[u8]) -> Result<(), String> {
        let memory = GlobalMemory::from_bytes(bytes)?;
        // SAFETY: the guard holds the clipboard open and the movable allocation
        // is unlocked. SetClipboardData takes ownership on success.
        unsafe { SetClipboardData(cf, Some(HANDLE(memory.handle.0))) }
            .map_err(|e| e.to_string())?;
        memory.into_raw();
        Ok(())
    }
}
impl Drop for Clipboard {
    fn drop(&mut self) {
        // SAFETY: Only a successful OpenClipboard constructs this thread-bound guard.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Copy/Cut as Explorer expects: CF_HDROP plus "Preferred DropEffect" (COPY|LINK or MOVE).
/// The data is fully rendered, so it outlives this process and needs no COM callbacks.
pub fn set_clipboard(owner: HWND, paths: &[PathBuf], cut: bool) -> Result<u32, String> {
    // Before emptying: a refused path leaves the clipboard as it was.
    let hdrop = hdrop_bytes(paths)?;
    let clipboard = Clipboard::open(Some(owner), 5)?;
    clipboard.empty().map_err(|e| e.to_string())?;
    clipboard.put(CF_HDROP.0 as u32, &hdrop)?;
    let effect = if cut {
        DROPEFFECT_MOVE
    } else {
        DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_LINK.0)
    };
    clipboard.put(preferred_effect(), &effect.0.to_le_bytes())?;
    // Capture while we still hold the clipboard open: a later writer must not get
    // its sequence attached to the paths we just wrote.
    Ok(clipboard_sequence())
}

/// Plain text on the clipboard (path bar > パスのコピー).
pub fn set_clipboard_text(owner: HWND, text: &str) -> Result<(), String> {
    let clipboard = Clipboard::open(Some(owner), 5)?;
    clipboard.empty().map_err(|e| e.to_string())?;
    let bytes: Vec<u8> = text
        .encode_utf16()
        .chain(Some(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    clipboard.put(CF_UNICODETEXT.0 as u32, &bytes)
}

/// Whole-window opacity (0.3..=1.0) through a layered window; 1.0 removes the layer.
pub fn set_opacity(hwnd: HWND, opacity: f32) {
    use windows::Win32::UI::WindowsAndMessaging::*;
    // SAFETY: Only the extended style bits are accessed; no window-owned pointer is read or installed.
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if opacity >= 0.995 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style & !(WS_EX_LAYERED.0 as isize));
        } else {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | WS_EX_LAYERED.0 as isize);
            let alpha = (opacity.clamp(0.3, 1.0) * 255.0).round() as u8;
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
        }
    }
}

fn optional_format<T>(result: windows::core::Result<T>) -> windows::core::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if matches!(error.code(), DV_E_FORMATETC | DV_E_CLIPFORMAT) => Ok(None),
        Err(error) => Err(error),
    }
}

struct Medium(STGMEDIUM);
impl Drop for Medium {
    fn drop(&mut self) {
        // SAFETY: each successful GetData transfers one medium to this guard.
        unsafe { ReleaseStgMedium(&mut self.0) };
    }
}
// Read foreign bytes via Windows. An address supplied by a window message may
// be invalid, and a global allocation may include uninitialized padding.
fn copy_process_bytes(address: *const std::ffi::c_void, bytes: &mut [u8]) -> bool {
    use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    let mut read = 0;
    // SAFETY: Windows checks the source range. The destination and byte count
    // output are valid writable storage for the entire call.
    unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address,
            bytes.as_mut_ptr().cast(),
            bytes.len(),
            Some(&mut read),
        )
        .is_ok()
            && read == bytes.len()
    }
}
impl Medium {
    fn get(data: &IDataObject, cf: u32) -> windows::core::Result<Option<Self>> {
        // SAFETY: the live data object stays on its owning STA. The descriptor
        // is valid through the call, and success transfers a medium to the guard.
        optional_format(unsafe { data.GetData(&etc(cf)) }).map(|medium| medium.map(Self))
    }

    fn with_locked_global<T>(
        &self,
        read: impl FnOnce(HGLOBAL, *const std::ffi::c_void, usize) -> windows::core::Result<T>,
    ) -> windows::core::Result<T> {
        if self.0.tymed != TYMED_HGLOBAL.0 as u32 {
            return Err(CLIPBRD_E_BAD_DATA.into());
        }
        struct Lock(HGLOBAL);
        impl Drop for Lock {
            fn drop(&mut self) {
                // SAFETY: this guard owns one successful lock count on the medium.
                let _ = unsafe { GlobalUnlock(self.0) };
            }
        }
        // SAFETY: the COM medium owns the checked union arm for this borrow.
        let h = unsafe { self.0.u.hGlobal };
        // SAFETY: a TYMED_HGLOBAL medium supplies a global memory handle.
        let ptr = unsafe { GlobalLock(h) };
        if ptr.is_null() {
            return Err(CLIPBRD_E_BAD_DATA.into());
        }
        let _lock = Lock(h);
        // SAFETY: the medium and lock keep the allocation live during the query.
        let size = unsafe { GlobalSize(h) };
        if size == 0 || size > isize::MAX as usize {
            return Err(CLIPBRD_E_BAD_DATA.into());
        }
        read(h, ptr, size)
    }
}
fn read_dword(data: &IDataObject, cf: u32) -> windows::core::Result<Option<u32>> {
    let Some(medium) = Medium::get(data, cf)? else {
        return Ok(None);
    };
    medium.with_locked_global(|_, ptr, size| {
        let mut bytes = [0; 4];
        if size < bytes.len() || !copy_process_bytes(ptr, &mut bytes) {
            return Err(CLIPBRD_E_BAD_DATA.into());
        }
        Ok(Some(u32::from_le_bytes(bytes)))
    })
}
fn write_dword(data: &IDataObject, cf: u32, value: u32) {
    let Ok(memory) = GlobalMemory::from_bytes(&value.to_le_bytes()) else {
        return;
    };
    let medium = STGMEDIUM {
        tymed: TYMED_HGLOBAL.0 as u32,
        u: STGMEDIUM_0 {
            hGlobal: memory.handle,
        },
        pUnkForRelease: std::mem::ManuallyDrop::new(None),
    };
    // SAFETY: the descriptor matches the unlocked global allocation; with
    // fRelease=true the COM object takes ownership only on success.
    if unsafe { data.SetData(&etc(cf), &medium, true) }.is_ok() {
        memory.into_raw();
    }
}

/// DragQueryFileW trusts the block: the list must start inside it and end with a double
/// NUL before its end. Another process supplies it, so check first.
fn hdrop_valid(bytes: &[u8]) -> bool {
    let Some(header) = bytes.get(..20) else {
        return false;
    };
    let at = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let wide = header[16..20] != [0; 4];
    let Some(list) = bytes.get(at..).filter(|_| at >= 20) else {
        return false;
    };
    // A pair of zero code units ends the list, or one zero for an empty list.
    if wide {
        if !at.is_multiple_of(2) || !list.len().is_multiple_of(2) {
            return false;
        }
        let units = list.as_chunks::<2>().0;
        units.first() == Some(&[0, 0]) || units.windows(2).any(|w| w == [[0, 0], [0, 0]])
    } else {
        list.first() == Some(&0) || list.windows(2).any(|w| w == [0, 0])
    }
}
pub(super) fn hdrop_paths(data: &IDataObject) -> windows::core::Result<Option<Vec<PathBuf>>> {
    let Some(medium) = Medium::get(data, CF_HDROP.0 as u32)? else {
        return Ok(None);
    };
    medium.with_locked_global(|h, ptr, size| {
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| windows::core::Error::from(E_OUTOFMEMORY))?;
        bytes.resize(size, 0);
        if !copy_process_bytes(ptr, &mut bytes) || !hdrop_valid(&bytes) {
            return Err(CLIPBRD_E_BAD_DATA.into());
        }
        let drop = HDROP(h.0);
        let mut paths = Vec::new();
        // SAFETY: The validated list stays locked, and IDataObject::GetData guarantees the returned data remains stable through its use.
        for i in 0..unsafe { DragQueryFileW(drop, u32::MAX, None) } {
            // SAFETY: i is below the count returned for this same locked list.
            let length = unsafe { DragQueryFileW(drop, i, None) };
            let capacity = length.checked_add(1).ok_or(CLIPBRD_E_BAD_DATA)?;
            let mut buffer = vec![0u16; capacity as usize];
            // SAFETY: The mutable UTF-16 slice supplies both the destination and its capacity.
            let len = unsafe { DragQueryFileW(drop, i, Some(&mut buffer)) } as usize;
            let units = buffer
                .get(..len)
                .ok_or_else(|| windows::core::Error::from(CLIPBRD_E_BAD_DATA))?;
            paths.push(PathBuf::from(OsString::from_wide(units)));
        }
        Ok(Some(paths))
    })
}

/// Reads file paths and the preferred effect from the clipboard (diagnostics and tests).
pub fn read_clipboard() -> Result<(Vec<PathBuf>, u32), String> {
    let (_, contents) = read_clipboard_contents()?;
    let paths = contents
        .paths
        .ok_or("クリップボードにファイルがありません")?;
    Ok((paths, contents.effect))
}

pub fn clipboard_sequence() -> u32 {
    // SAFETY: The API reads a system counter without taking any pointers.
    unsafe { GetClipboardSequenceNumber() }
}
/// Non-file clipboard contents clear decorations; access errors are retried.
pub fn clipboard_file_marks() -> Result<(u32, Vec<PathBuf>, bool), String> {
    let (sequence, contents) = read_clipboard_contents()?;
    Ok((
        sequence,
        contents.paths.unwrap_or_default(),
        is_cut(contents.effect),
    ))
}

/// Files on the clipboard. `paths` is None for Shell items without file system paths.
pub struct Clip {
    pub paths: Option<Vec<PathBuf>>,
    pub moved: bool,
    pub sequence: u32,
    data: Option<IDataObject>,
}
/// Call on a thread that owns an [`Apartment`].
pub fn read_clip() -> Result<Clip, String> {
    // Render native file drops before taking the sequence used for cut completion.
    // OLE GetData can supply the paths without rendering the native format.
    if let Ok(clipboard) = Clipboard::open(None, 1) {
        clipboard.render_file_drop();
    }
    let (sequence, contents) = read_clipboard_contents()?;
    if contents.paths.is_none() && !contents.virtual_items {
        return Err("クリップボードにファイルがありません".into());
    }
    Ok(Clip {
        // Ordinary paths need no COM reference while the user resolves conflicts.
        data: contents.paths.is_none().then_some(contents.data),
        paths: contents.paths,
        moved: is_cut(contents.effect),
        sequence,
    })
}

fn is_cut(effect: u32) -> bool {
    effect & DROPEFFECT_MOVE.0 != 0 && effect & DROPEFFECT_COPY.0 == 0
}

struct ClipboardContents {
    data: IDataObject,
    paths: Option<Vec<PathBuf>>,
    effect: u32,
    virtual_items: bool,
}
const CLIPBOARD_READ_ATTEMPTS: usize = 8;

// Sequence checks improve consistency; delayed rendering can defer sequence updates,
// so this is not a transactional snapshot. Never reuse a partially read attempt.
fn read_consistent<T>(
    mut read: impl FnMut() -> windows::core::Result<T>,
    mut sequence: impl FnMut() -> u32,
    mut pause: impl FnMut(),
) -> Result<(u32, T), String> {
    let mut last = String::new();
    for attempt in 0..CLIPBOARD_READ_ATTEMPTS {
        let before = sequence();
        let result = read();
        let after = sequence();
        if before == 0 || after == 0 {
            return Err("クリップボードの変更番号を取得できません".into());
        }
        if before != after {
            drop(result);
            last = "読み取り中にクリップボードが変更されました".into();
        } else {
            match result {
                Ok(value) => return Ok((after, value)),
                Err(error) if error.code() == CLIPBRD_E_CANT_OPEN => last = error.to_string(),
                Err(error) => return Err(format!("クリップボードを取得できません: {error}")),
            }
        }
        if attempt + 1 < CLIPBOARD_READ_ATTEMPTS {
            pause();
        }
    }
    Err(format!(
        "クリップボードを取得できません（{CLIPBOARD_READ_ATTEMPTS}回試行）: {last}"
    ))
}
fn read_clipboard_contents() -> Result<(u32, ClipboardContents), String> {
    read_consistent(
        || {
            // SAFETY: callers own an STA Apartment; no shared mutex spans these COM calls.
            let data = unsafe { OleGetClipboard() }?;
            read_clipboard_object(data)
        },
        clipboard_sequence,
        || std::thread::sleep(Duration::from_millis(10)),
    )
}

fn read_clipboard_object(data: IDataObject) -> windows::core::Result<ClipboardContents> {
    let paths = hdrop_paths(&data)?;
    let virtual_items = if paths.is_none() {
        // SAFETY: The data object is used on the acquiring STA; the descriptor is readable for the call.
        optional_format(unsafe {
            data.QueryGetData(&etc(ClipboardFormat::ShellIdList.id()))
                .ok()
        })?
        .is_some()
    } else {
        false
    };
    // Missing format means COPY; an access error or malformed DWORD never does.
    let effect = read_dword(&data, preferred_effect())?.unwrap_or(DROPEFFECT_COPY.0);
    Ok(ClipboardContents {
        data,
        paths,
        effect,
        virtual_items,
    })
}

fn operation(flags: FILEOPERATION_FLAGS) -> Result<IFileOperation, String> {
    // SAFETY: Callers run on an initialized STA and the returned owning interface stays on that thread.
    unsafe {
        let op: IFileOperation =
            CoCreateInstance(&FileOperation, None, CLSCTX_ALL).map_err(|e| e.to_string())?;
        op.SetOperationFlags(flags).map_err(|e| e.to_string())?;
        Ok(op)
    }
}
fn item(path: &Path) -> Result<IShellItem, String> {
    let wide = wide(path)?;
    // SAFETY: wide owns a NUL-terminated buffer for this synchronous parse on the caller STA.
    unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }
        .map_err(|e| format!("{}: {e}", shell_path(path).display()))
}
/// Items from several folders (search results) as one Shell selection.
pub fn item_array(paths: &[PathBuf]) -> Result<IShellItemArray, String> {
    let mut pidls: Vec<*const windows::Win32::UI::Shell::Common::ITEMIDLIST> = Vec::new();
    let mut failed = None;
    for path in paths {
        let wide = match wide(path) {
            Ok(wide) => wide,
            Err(e) => {
                failed = Some(e);
                break;
            }
        };
        let mut pidl = std::ptr::null_mut();
        // SAFETY: The input is NUL-terminated and pidl is a writable output slot for this call.
        match unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut pidl, 0, None) } {
            Ok(()) => pidls.push(pidl),
            Err(e) => {
                failed = Some(format!("{}: {e}", shell_path(path).display()));
                break;
            }
        }
    }
    let array = match failed {
        // SAFETY: Every PIDL came from a successful parse and remains allocated through array creation.
        None => unsafe { SHCreateShellItemArrayFromIDLists(&pidls) }.map_err(|e| e.to_string()),
        Some(e) => Err(e),
    };
    for pidl in pidls {
        // SAFETY: These PIDLs are owned task allocations returned by SHParseDisplayName.
        unsafe { CoTaskMemFree(Some(pidl as *const _)) };
    }
    array
}
/// Drags `paths` out to another app (a browser's upload field, Explorer, ...) as Explorer
/// does: the Shell's own data object, copy / move / link left to the drop target, which
/// also carries out a move. Blocks in the system's drag loop; call on the window's thread
/// with nothing borrowed. Returns the effect the target chose.
pub fn drag_out(paths: &[PathBuf]) -> Result<DROPEFFECT, String> {
    // SAFETY: The Shell item array is created on this STA and stays alive through binding.
    let data: IDataObject = unsafe { item_array(paths)?.BindToHandler(None, &BHID_DataObject) }
        .map_err(|e| e.to_string())?;
    let allowed = DROPEFFECT(DROPEFFECT_COPY.0 | DROPEFFECT_MOVE.0 | DROPEFFECT_LINK.0);
    // SAFETY: The UI OLE apartment and the owned source data object remain live through the modal call.
    unsafe { SHDoDragDrop(None, &data, None::<&IDropSource>, allowed) }.map_err(|e| e.to_string())
}
/// The mouse position in `hwnd`'s client area, in physical pixels.
pub fn cursor_in(hwnd: HWND) -> (i32, i32) {
    let mut point = POINT::default();
    // SAFETY: GetCursorPos receives exclusive writable POINT storage.
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point);
        let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut point);
    }
    (point.x, point.y)
}
fn finish(op: &IFileOperation) -> Result<bool, String> {
    finish_reported(op, |_, _| {})
}

fn finish_reported(
    op: &IFileOperation,
    report: impl FnOnce(HRESULT, Option<bool>),
) -> Result<bool, String> {
    // SAFETY: The operation is owned by the current STA and remains live throughout callbacks.
    unsafe {
        let performed = op.PerformOperations();
        let aborted = op.GetAnyOperationsAborted().ok().map(|b| b.as_bool());
        report(performed.as_ref().err().map_or(S_OK, |e| e.code()), aborted);
        let aborted = aborted.unwrap_or(true);
        match performed {
            Err(e) if !aborted => Err(e.to_string()),
            _ => Ok(aborted),
        }
    }
}

struct DeleteProgress {
    operation: std::thread::ThreadId,
    confirmed: Box<dyn Fn() + Send + Sync>,
}

#[derive(Clone)]
pub struct PasteDestinations {
    root: Arc<PathBuf>,
    names: Arc<Mutex<HashSet<OsString>>>,
}

impl PasteDestinations {
    pub fn new(dir: &Path) -> Self {
        Self {
            root: Arc::new(shell_path(dir)),
            names: Arc::default(),
        }
    }

    pub fn take(&self) -> HashSet<OsString> {
        std::mem::take(&mut *self.names.lock().unwrap())
    }

    fn record(&self, item: Item) {
        let Some(item) = item.as_ref() else { return };
        // SAFETY: The callback receives an interface valid on the operation STA.
        let Ok(path) = (unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }) else {
            return;
        };
        // SAFETY: Successful GetDisplayName returned a live, NUL-terminated task allocation.
        let destination = unsafe { OsString::from_wide(path.as_wide()) };
        // SAFETY: GetDisplayName transferred this task allocation and its borrowed contents are no longer used.
        unsafe { CoTaskMemFree(Some(path.0.cast())) };
        let destination = shell_path(Path::new(&destination));
        let Ok(relative) = destination.strip_prefix(self.root.as_path()) else {
            return;
        };
        // A confirmed transfer into a merged folder selects that folder in the pane.
        if let Some(std::path::Component::Normal(name)) = relative.components().next() {
            self.names.lock().unwrap().insert(name.to_os_string());
        }
    }
}

#[windows::core::implement(IFileOperationProgressSink)]
#[derive(Default)]
struct OperationProgress {
    missed: Arc<AtomicBool>,
    deleting: Option<DeleteProgress>,
    destinations: Option<PasteDestinations>,
}
impl OperationProgress {
    fn transferred(&self, hr: HRESULT, item: Item, completed: bool) -> windows::core::Result<()> {
        if completed && let Some(destinations) = &self.destinations {
            destinations.record(item);
        }
        self.note(hr)
    }

    fn note(&self, hr: HRESULT) -> windows::core::Result<()> {
        if hr.is_err() || hr == COPYENGINE_S_USER_IGNORED {
            self.missed.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
}
type Item<'a> = windows::core::Ref<'a, IShellItem>;
impl IFileOperationProgressSink_Impl for OperationProgress_Impl {
    fn StartOperations(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, hr: HRESULT) -> windows::core::Result<()> {
        if let Some(deleting) = &self.deleting {
            crate::recovery::record(format!(
                "delete: Shell finished; thread={:?} HRESULT=0x{:08X}",
                deleting.operation, hr.0 as u32
            ));
        }
        Ok(())
    }
    fn PreRenameItem(&self, _: u32, _: Item, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Item,
        _: &PCWSTR,
        hr: HRESULT,
        _: Item,
    ) -> windows::core::Result<()> {
        self.note(hr)
    }
    fn PreMoveItem(&self, _: u32, _: Item, _: Item, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Item,
        _: Item,
        _: &PCWSTR,
        hr: HRESULT,
        created: Item,
    ) -> windows::core::Result<()> {
        // Same-volume moves can complete without traversing the item's children.
        self.transferred(
            hr,
            created,
            matches!(hr, S_OK | COPYENGINE_S_DONT_PROCESS_CHILDREN),
        )
    }
    fn PreCopyItem(&self, _: u32, _: Item, _: Item, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Item,
        _: Item,
        _: &PCWSTR,
        hr: HRESULT,
        created: Item,
    ) -> windows::core::Result<()> {
        self.transferred(hr, created, hr == S_OK)
    }
    fn PreDeleteItem(&self, _: u32, _: Item) -> windows::core::Result<()> {
        if let Some(deleting) = &self.deleting {
            (deleting.confirmed)();
        }
        Ok(())
    }
    fn PostDeleteItem(
        &self,
        _: u32,
        item: Item,
        hr: HRESULT,
        _: Item,
    ) -> windows::core::Result<()> {
        if let Some(deleting) = &self.deleting
            && (hr.is_err() || hr == COPYENGINE_S_USER_IGNORED)
        {
            let path = item
                .as_ref()
                .map(diagnostic_item_path)
                .unwrap_or_else(|| "<null item>".into());
            // The copy engine can report this only after its retry/skip dialog closes.
            // Do not interpret this timestamp as the moment the lock was acquired.
            crate::recovery::record(format!(
                "delete: item failed/skipped; thread={:?} path={path:?} HRESULT=0x{:08X} error={}",
                deleting.operation,
                hr.0 as u32,
                windows::core::Error::from_hresult(hr)
            ));
        }
        self.note(hr)
    }
    fn PreNewItem(&self, _: u32, _: Item, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Item,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        hr: HRESULT,
        _: Item,
    ) -> windows::core::Result<()> {
        self.note(hr)
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> windows::core::Result<()> {
        Ok(())
    }
}

fn diagnostic_item_path(item: &IShellItem) -> String {
    // SAFETY: The item stays on its STA; successful GetDisplayName returns NUL-terminated task memory freed below.
    unsafe {
        match item.GetDisplayName(SIGDN_FILESYSPATH) {
            Ok(path) => {
                let text = path.to_string().unwrap_or_else(|_| "<invalid path>".into());
                CoTaskMemFree(Some(path.0.cast()));
                text
            }
            Err(e) => format!("<path unavailable: {e}>"),
        }
    }
}

#[derive(Debug, Default)]
pub struct Transferred {
    pub aborted: bool,
    /// The copy engine left some items out (the user skipped an error in its dialog). The
    /// replaced items are kept: one may hold the only copy of what was left out.
    pub missed: bool,
    /// Replaced items still under their temporary name: the new item already took the
    /// name when the paste stopped, or deleting the old one failed.
    pub kept: Vec<PathBuf>,
}
/// Runs a plan whose conflicts the user already resolved: the copy engine never prompts.
/// Items being replaced are renamed aside first, and deleted (without the Recycle Bin, the
/// user's choice) only once the paste succeeded; otherwise they get their names back.
/// Call on a thread that owns an [`Apartment`].
pub fn transfer(
    plan: &crate::paste::Plan,
    destinations: Option<&PasteDestinations>,
    changes: &mut crate::ChangedFolders,
) -> Result<Transferred, String> {
    // The last check before anything is renamed or overwritten.
    let inside = plan.verify()?;
    let direct = beyond_shell(plan, &inside)?;
    // Execution can leave changes behind on error, including a failed restoration.
    for replacement in &plan.replacements {
        changes.include_invalidated_item(&replacement.path);
    }
    for step in &plan.ops {
        changes.include(&step.dir);
        if plan.moved {
            changes.include_invalidated_item(&step.source);
        }
    }
    for source in plan.merged_sources() {
        changes.include_invalidated_item(source);
    }
    changes.resolve_folders();
    let aside = set_aside(
        plan.replacements
            .iter()
            .map(|replacement| &replacement.path),
    )?;
    // A backup name can itself be a planned destination. Never copy into a
    // backup that will be deleted on success.
    if !aside.is_empty() && plan.changed() {
        return Err(with_kept(
            "退避後に貼り付け先が変わったため中止しました".into(),
            &restore(&aside),
        ));
    }
    // A source inside a replaced item (Folder\Folder replacing Folder) moved aside with it.
    let sources: Vec<PathBuf> = plan
        .ops
        .iter()
        .zip(inside)
        .map(|(op, inside)| {
            inside.map_or_else(|| op.source.clone(), |(i, rest)| aside[i].1.join(rest))
        })
        .collect();
    match paste_ops(plan, &sources, &direct, destinations) {
        Ok((false, false)) => Ok(Transferred {
            kept: delete_aside(&aside, &plan.replacements),
            ..Default::default()
        }),
        Ok((aborted, missed)) => Ok(Transferred {
            aborted,
            missed,
            kept: restore(&aside),
        }),
        Err(e) => Err(with_kept(e, &restore(&aside))),
    }
}
/// Appended to a failure: where replaced items were left, so the user can find them.
pub fn with_kept(message: String, kept: &[PathBuf]) -> String {
    if kept.is_empty() {
        return message;
    }
    let names: Vec<_> = kept
        .iter()
        .filter_map(|p| p.file_name())
        .map(|n| n.to_string_lossy())
        .collect();
    format!(
        "{message}（置換前のフォルダが残っています: {}）",
        names.join("、")
    )
}
/// Same-folder renames: instant, and they fail rather than replace an existing item.
/// A virus scanner or the indexer may hold something inside open for a moment (the copy
/// engine's own deletes wait that out too), so a busy item is retried for about a second.
fn rename_plain(from: &Path, to: &Path) -> windows::core::Result<()> {
    move_plain(from, to, MOVE_FILE_FLAGS(0))
}
/// A move within one volume (no copy fallback), for renames and for items the copy engine
/// cannot reach. A folder moves as one rename, however deep it goes.
fn move_plain(from: &Path, to: &Path, flags: MOVE_FILE_FLAGS) -> windows::core::Result<()> {
    let wide = |p: &Path| -> Vec<u16> {
        verbatim(p)
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect()
    };
    let (from, to) = (wide(from), wide(to));
    let busy = [
        ERROR_SHARING_VIOLATION,
        ERROR_LOCK_VIOLATION,
        ERROR_ACCESS_DENIED,
    ];
    for _ in 0..10 {
        // SAFETY: Both owned buffers are NUL-terminated and live through each retry.
        match unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), flags) } {
            Err(e) if busy.iter().any(|c| e.code() == c.to_hresult()) => {
                std::thread::sleep(Duration::from_millis(100))
            }
            done => return done,
        }
    }
    // SAFETY: The same terminated buffers remain live through the final attempt.
    unsafe { MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), flags) }
}
/// Longest path (UTF-16 units) the copy engine handles. It has no long-path support, even
/// with long paths enabled in Windows: past this it fails partway, leaving a split tree.
const SHELL_MAX: usize = 259;
/// CreateDirectory keeps room for an 8.3 file name inside a new folder.
const FOLDER_ROOM: usize = 12;
/// How far the deepest item below folder `dir` reaches past its path, counting
/// [`FOLDER_ROOM`] for folders. Links are not followed. Stops once past `limit`.
fn reach(dir: &Path, limit: usize) -> Result<usize, String> {
    use std::os::windows::fs::MetadataExt;
    let mut deepest = FOLDER_ROOM;
    let error = |e| format!("パス長を確認できません: {}: {e}", dir.display());
    let mut entries = std::fs::read_dir(dir).map_err(error)?;
    while deepest <= limit {
        let Some(entry) = entries.next() else { break };
        let entry = entry.map_err(error)?;
        let attributes = entry.metadata().map_err(error)?.file_attributes();
        let here = 1 + entry.file_name().encode_wide().count();
        let below = if attributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
            0
        } else if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            FOLDER_ROOM
        } else {
            reach(&entry.path(), limit.saturating_sub(here))?
        };
        deepest = deepest.max(here + below);
    }
    Ok(deepest)
}
fn exceeds_shell(
    source: &Path,
    target: &Path,
    source_extra: usize,
    target_extra: usize,
) -> Result<bool, String> {
    use std::os::windows::fs::MetadataExt;
    let len = |p: &Path| shell_path(p).as_os_str().encode_wide().count();
    let base = (len(source) + source_extra).max(len(target) + target_extra);
    let attributes = std::fs::symlink_metadata(source)
        .map_err(|e| format!("{}: {e}", source.display()))?
        .file_attributes();
    let extent = if attributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        0
    } else if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        FOLDER_ROOM
    } else {
        reach(source, SHELL_MAX.saturating_sub(base))?
    };
    Ok(base + extent > SHELL_MAX)
}

/// For each op, whether it goes past [`SHELL_MAX`] and is moved here instead of by the copy
/// engine. Checked before anything changes: a long copy, or a long move to another volume,
/// refuses the whole paste. `inside` is from [`crate::paste::Plan::verify`].
fn beyond_shell(
    plan: &crate::paste::Plan,
    inside: &[Option<(usize, PathBuf)>],
) -> Result<Vec<bool>, String> {
    let mut direct = Vec::new();
    for (op, inside) in plan.ops.iter().zip(inside) {
        // A source inside a replaced folder is reached through its set-aside name.
        let aside = if inside.is_some() {
            "~enyfile-old-99".len()
        } else {
            0
        };
        let long = exceeds_shell(&op.source, &op.target(), aside, 0)?;
        if long {
            let volume = |p: &Path| crate::pathid::volume(&verbatim(p));
            let from = op.source.parent().and_then(volume);
            if !plan.moved || from.is_none() || from != volume(&op.dir) {
                return Err(format!(
                    "パスが{}文字を超える項目があるため中止しました（Windows のコピーエンジンが扱えません。同じドライブ内の移動はできます）: {}",
                    SHELL_MAX + 1,
                    shell_path(&op.source).display()
                ));
            }
        }
        direct.push(long);
    }
    Ok(direct)
}
/// `name~enyfile-old` (then `-2`, `-3`...): recognizable if a crash leaves it behind.
fn set_aside<'a>(
    paths: impl IntoIterator<Item = &'a PathBuf>,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let mut aside = Vec::new();
    for path in paths {
        let mut renamed = Err(String::new());
        for n in 1..100 {
            let mut name = path.file_name().unwrap_or_default().to_os_string();
            name.push(if n == 1 {
                "~enyfile-old".to_string()
            } else {
                format!("~enyfile-old-{n}")
            });
            let temp = path.with_file_name(name);
            match rename_plain(path, &temp) {
                Ok(()) => {
                    renamed = Ok(temp);
                    break;
                }
                Err(e)
                    if [ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS]
                        .iter()
                        .any(|c| e.code() == c.to_hresult()) => {}
                Err(e) => {
                    renamed = Err(e.message());
                    break;
                }
            }
        }
        match renamed {
            Ok(temp) => aside.push((path.clone(), temp)),
            Err(e) => {
                let e = format!(
                    "置換するフォルダを退避できません: {}: {e}",
                    shell_path(path).display()
                );
                return Err(with_kept(e, &restore(&aside)));
            }
        }
    }
    Ok(aside)
}
/// Back to the original names. One the new item already took stays aside: after a move
/// it holds the moved data, so neither side may be deleted. Returns what stayed aside.
fn restore(aside: &[(PathBuf, PathBuf)]) -> Vec<PathBuf> {
    let mut kept: Vec<PathBuf> = aside
        .iter()
        .rev()
        .filter(|(path, temp)| rename_plain(temp, path).is_err())
        .map(|(_, temp)| temp.clone())
        .collect();
    kept.reverse();
    kept
}
/// Returns what could not be deleted.
fn delete_aside(
    aside: &[(PathBuf, PathBuf)],
    replacements: &[crate::paste::Replacement],
) -> Vec<PathBuf> {
    if aside.is_empty() {
        return Vec::new();
    }
    let _ = operation(FOF_NOCONFIRMATION).and_then(|op| {
        for ((_, temp), replacement) in aside.iter().zip(replacements) {
            if crate::pathid::ident(temp) != Some(replacement.id) {
                continue;
            }
            if exceeds_shell(temp, temp, 0, 0).unwrap_or(false) {
                // This tree has already been replaced. Use the long-path-aware filesystem
                // operation for its old name. remove_dir_all does not traverse junctions.
                let _ = std::fs::remove_dir_all(verbatim(temp));
                continue;
            }
            if let Ok(item) = item(temp) {
                // SAFETY: The live item and operation belong to this STA; the Shell retains its own queued reference.
                let _ = unsafe { op.DeleteItem(&item, None) };
            }
        }
        finish(&op)
    });
    aside
        .iter()
        .map(|(_, temp)| temp.clone())
        .filter(|temp| {
            !std::fs::symlink_metadata(temp)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        })
        .collect()
}
/// The copies and moves themselves: whether aborted, and whether any item was left out.
/// `direct` ops (see [`beyond_shell`]) are moved here, after the copy engine's, unless the
/// user aborted those.
fn paste_ops(
    plan: &crate::paste::Plan,
    sources: &[PathBuf],
    direct: &[bool],
    destinations: Option<&PasteDestinations>,
) -> Result<(bool, bool), String> {
    let steps = || plan.ops.iter().zip(sources).zip(direct);
    let (aborted, missed) = shell_ops(
        plan,
        steps().filter(|(_, d)| !**d).map(|(s, _)| s),
        destinations,
    )?;
    if !aborted {
        for ((step, source), _) in steps().filter(|(_, d)| **d) {
            let flags = if step.overwrites.is_some() {
                MOVEFILE_REPLACE_EXISTING
            } else {
                MOVE_FILE_FLAGS(0)
            };
            move_plain(source, &step.target(), flags)
                .map_err(|e| format!("{}: {}", shell_path(source).display(), e.message()))?;
        }
    }
    Ok((aborted, missed))
}
fn shell_ops<'a>(
    plan: &crate::paste::Plan,
    steps: impl Iterator<Item = (&'a crate::paste::Op, &'a PathBuf)>,
    destinations: Option<&PasteDestinations>,
) -> Result<(bool, bool), String> {
    let mut steps = steps.peekable();
    if steps.peek().is_none() {
        return Ok((false, false));
    }
    let op = operation(FILEOPERATION_FLAGS(
        FOF_ALLOWUNDO.0 | FOF_NOCONFIRMATION.0 | FOF_NOCONFIRMMKDIR.0,
    ))?;
    let missed = Arc::new(AtomicBool::new(false));
    let sink: IFileOperationProgressSink = OperationProgress {
        missed: missed.clone(),
        destinations: destinations.cloned(),
        ..Default::default()
    }
    .into();
    let mut folders = std::collections::HashMap::new();
    // SAFETY: the caller owns an STA Apartment. COM interfaces stay on this thread;
    // CopyItem/MoveItem capture their arguments when queued, so each UTF-16 name only
    // needs to live through that call. The operation retains its advised sink to finish.
    unsafe {
        op.Advise(&sink).map_err(|e| e.to_string())?;
        for (step, source) in steps {
            if !folders.contains_key(&step.dir) {
                folders.insert(step.dir.clone(), item(&step.dir)?);
            }
            let name: Option<Vec<u16>> = step
                .name
                .as_ref()
                .map(|n| n.encode_utf16().chain(Some(0)).collect());
            let name = name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr()));
            let source = item(source)?;
            if plan.moved {
                op.MoveItem(&source, &folders[&step.dir], name, None)
            } else {
                op.CopyItem(&source, &folders[&step.dir], name, None)
            }
            .map_err(|e| e.to_string())?;
        }
    }
    let aborted = finish(&op)?;
    Ok((aborted, missed.load(Ordering::Relaxed)))
}
/// Ctrl+V into the items' own folder: Explorer-style "name - コピー" duplicates, no prompt.
pub fn duplicate(
    paths: &[PathBuf],
    destination: &Path,
    destinations: &PasteDestinations,
    changes: &mut crate::ChangedFolders,
) -> Result<(bool, bool), String> {
    // The Shell picks the localized collision suffix and may add a number.
    const COLLISION_ROOM: usize = 16;
    os_path(destination)?;
    for path in paths {
        os_path(path)?;
        let name = path
            .file_name()
            .ok_or("複製する項目の名前を取得できません")?;
        if exceeds_shell(path, &destination.join(name), 0, COLLISION_ROOM)? {
            return Err(format!(
                "Windows のコピーエンジンで扱えるパス長を超えるため複製を中止しました: {}",
                path.display()
            ));
        }
    }

    let op = operation(FILEOPERATION_FLAGS(
        FOF_ALLOWUNDO.0 | FOF_RENAMEONCOLLISION.0,
    ))?;
    let target = item(destination)?;
    let (sink, missed) = paste_sink(destinations);
    // SAFETY: The operation retains its sink and queued items on the caller STA; no replacement name is supplied.
    unsafe {
        op.Advise(&sink).map_err(|e| e.to_string())?;
        for path in paths {
            op.CopyItem(&item(path)?, &target, PCWSTR::null(), None)
                .map_err(|e| e.to_string())?;
        }
    }
    changes.include(destination);
    changes.resolve_folders();
    Ok((finish(&op)?, missed.load(Ordering::Relaxed)))
}
/// After moving cut items: tell the source (delete-on-paste protocol) and clear the clipboard
/// so a second paste cannot refer to files that are gone. Skipped if the clipboard changed.
pub fn finish_cut(sequence: u32, sources: &[PathBuf]) {
    if sequence == 0 || clipboard_sequence() != sequence {
        return;
    }
    let Ok((current, contents)) = read_clipboard_contents() else {
        return;
    };
    if current != sequence || contents.paths.as_deref() != Some(sources) || !is_cut(contents.effect)
    {
        return;
    }
    if !Clipboard::open(None, 50).is_ok_and(|clipboard| clipboard.matches_cut_sequence(sequence)) {
        return;
    }
    // Notify the source without holding the native clipboard open. An optimized move
    // has already removed the sources, so the source must not delete anything.
    write_dword(
        &contents.data,
        ClipboardFormat::PerformedDropEffect.id(),
        DROPEFFECT_NONE.0,
    );
    write_dword(
        &contents.data,
        ClipboardFormat::PasteSucceeded.id(),
        DROPEFFECT_MOVE.0,
    );
    if let Ok(clipboard) = Clipboard::open(None, 50)
        // Keep the clipboard open from this check through EmptyClipboard.
        && clipboard.matches_cut_sequence(sequence)
    {
        let _ = clipboard.empty();
    }
}
/// Fallback for clipboard items without file system paths (e.g. some virtual folders):
/// hands the data object to the copy engine, which then shows its own Windows dialogs.
/// Call on a thread that owns an [`Apartment`].
pub fn paste_shell_items(
    destination: &Path,
    clip: &Clip,
    destinations: &PasteDestinations,
    changes: &mut crate::ChangedFolders,
) -> Result<(bool, bool), String> {
    let data = clip
        .data
        .as_ref()
        .ok_or("仮想項目のデータを取得できません")?;
    // SAFETY: The clipboard object, destination and operation stay on the OLE STA through transfer.
    unsafe {
        let op = operation(FOF_ALLOWUNDO)?;
        let target = item(destination)?;
        let (sink, missed) = paste_sink(destinations);
        op.Advise(&sink).map_err(|e| e.to_string())?;
        // Retain the data object acquired with the effect, rather than rereading
        // a different clipboard here with a stale COPY/MOVE decision.
        let items: windows::core::IUnknown = data.cast().map_err(|e| e.to_string())?;
        if clip.moved {
            op.MoveItems(&items, &target)
        } else {
            op.CopyItems(&items, &target)
        }
        .map_err(|e| e.to_string())?;
        changes.include(destination);
        changes.resolve_folders();
        changes.unknown_sources = clip.moved;
        Ok((finish(&op)?, missed.load(Ordering::Relaxed)))
    }
}

fn paste_sink(destinations: &PasteDestinations) -> (IFileOperationProgressSink, Arc<AtomicBool>) {
    let missed = Arc::new(AtomicBool::new(false));
    let sink = OperationProgress {
        missed: missed.clone(),
        destinations: Some(destinations.clone()),
        ..Default::default()
    }
    .into();
    (sink, missed)
}

/// F2 rename through the Shell (undoable from Explorer like any Shell rename).
/// Names differing only in leading spaces use Win32: the Shell treats them as equal.
pub fn rename(path: &Path, name: &str, changes: &mut crate::ChangedFolders) -> Result<(), String> {
    if let Some(old) = path.file_name().and_then(|n| n.to_str())
        && old != name
        && old
            .trim_start_matches(' ')
            .eq_ignore_ascii_case(name.trim_start_matches(' '))
        && (old.starts_with(' ') || name.starts_with(' '))
    {
        let target = path.with_file_name(name);
        os_path(path)?;
        os_path(&target)?;
        // No replace flag: an existing destination must remain untouched.
        changes.include_invalidated_item(path);
        changes.resolve_folders();
        rename_plain(path, &target).map_err(|e| e.to_string())?;
        return Ok(());
    }
    let _ole = Apartment::new()?;
    let op = operation(FOF_ALLOWUNDO)?;
    let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    // SAFETY: The name buffer is NUL-terminated and lives through queuing, which captures the name.
    unsafe { op.RenameItem(&item(path)?, PCWSTR(name.as_ptr()), None) }
        .map_err(|e| e.to_string())?;
    changes.include_invalidated_item(path);
    changes.resolve_folders();
    match finish(&op)? {
        false => Ok(()),
        true => Err("名前の変更は中止されました".into()),
    }
}

/// Recycle Bin by default; `permanent` matches Shift+Delete. Windows shows its own confirmation;
/// `deleting` is called once it is answered yes and the first item is about to go.
pub fn delete(
    paths: &[PathBuf],
    permanent: bool,
    deleting: impl Fn() + Send + Sync + 'static,
    changes: &mut crate::ChangedFolders,
) -> Result<bool, String> {
    let started = Instant::now();
    crate::recovery::record(format!(
        "delete: requested; thread={:?} permanent={permanent} paths={paths:?}",
        std::thread::current().id()
    ));
    let flags = if permanent {
        FOF_WANTNUKEWARNING
    } else {
        FILEOPERATION_FLAGS(FOF_ALLOWUNDO.0 | FOFX_RECYCLEONDELETE.0)
    };
    let result = delete_inner(paths, flags, deleting, changes);
    crate::recovery::checkpoint(format!(
        "delete: returned; thread={:?} elapsed_ms={} result={result:?}",
        std::thread::current().id(),
        started.elapsed().as_millis()
    ));
    result
}

fn delete_inner(
    paths: &[PathBuf],
    flags: FILEOPERATION_FLAGS,
    deleting: impl Fn() + Send + Sync + 'static,
    changes: &mut crate::ChangedFolders,
) -> Result<bool, String> {
    let _ole = Apartment::new()?;
    let op = operation(flags)?;
    let operation = std::thread::current().id();
    // The first PreDeleteItem is delivered after the Shell's confirmation.
    let started = Arc::new(AtomicBool::new(false));
    let once = started.clone();
    let deleting = move || {
        if !once.swap(true, Ordering::Relaxed) {
            crate::recovery::record(format!(
                "delete: confirmation accepted; thread={:?}",
                operation
            ));
            deleting();
        }
    };
    let missed = Arc::new(AtomicBool::new(false));
    let sink: IFileOperationProgressSink = OperationProgress {
        missed: missed.clone(),
        deleting: Some(DeleteProgress {
            operation,
            confirmed: Box::new(deleting),
        }),
        ..Default::default()
    }
    .into();
    // SAFETY: The operation and its progress sink stay on the initialized STA through execution.
    unsafe {
        op.Advise(&sink).map_err(|e| e.to_string())?;
        for path in paths {
            op.DeleteItem(&item(path)?, None)
                .map_err(|e| e.to_string())?;
        }
    }
    let candidates = crate::ChangedFolders::for_delete(paths);
    let result = finish_reported(&op, |hr, aborted| {
        crate::recovery::record(format!(
            "delete: PerformOperations; thread={:?} HRESULT=0x{:08X} aborted={aborted:?}",
            operation, hr.0 as u32,
        ));
    });
    // PreDeleteItem runs after confirmation, before any item can be deleted.
    if started.load(Ordering::Relaxed) {
        *changes = candidates;
    }
    Ok(result? || missed.load(Ordering::Relaxed))
}

/// Starts in the file's own folder, as from Explorer: without it a .bat or .exe would run in
/// enyFile's working folder and miss the files next to it.
pub fn open(path: &Path) -> Result<(), String> {
    // Let Windows choose the default verb. Fonts can have "preview" but no "open".
    execute(None, path, path.parent())
}

/// Inspect a .lnk only on explicit activation, on a worker. Never call Resolve:
/// no target search, repair, installer activation, or saving changes to the link.
/// Some = an existing filesystem folder; None = an existing ordinary file.
/// Failure must not fall through to executing an unclassified shortcut.
pub fn shortcut_folder(path: &Path) -> Result<Option<PathBuf>, String> {
    let _ole = Apartment::new()?;
    let file = wide(path)?;
    // SAFETY: The apartment outlives the interfaces, file is NUL-terminated, and GetPath receives a writable slice.
    let target = unsafe {
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
        link.cast::<IPersistFile>()
            .map_err(|e| e.to_string())?
            .Load(PCWSTR(file.as_ptr()), STGM_READ)
            .map_err(|e| e.to_string())?;
        let mut buffer = vec![0u16; 32_768];
        // Flags 0 asks for the normal target path (not the unexpanded RAWPATH).
        // GetArguments/GetWorkingDirectory are intentionally not used.
        link.GetPath(&mut buffer, std::ptr::null_mut(), 0)
            .map_err(|e| e.to_string())?;
        let len = buffer
            .iter()
            .position(|&c| c == 0)
            .filter(|&n| n > 0 && n < buffer.len() - 1)
            .ok_or("ショートカットのリンク先を通常のパスとして取得できません")?;
        PathBuf::from(OsString::from_wide(&buffer[..len]))
    };
    shortcut_target_folder(&target)
}

fn shortcut_target_folder(target: &Path) -> Result<Option<PathBuf>, String> {
    use std::path::{Component, Prefix};
    // Only absolute filesystem paths, never shell names, URLs, devices or pipes.
    let filesystem = match target.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) => true,
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                !matches!(server.to_str(), Some("." | "?")) && !share.is_empty()
            }
            _ => false,
        },
        _ => false,
    };
    if !target.is_absolute() || !filesystem {
        return Err("ショートカットのリンク先が通常の絶対パスではありません".into());
    }
    let target = os_path(target)?;
    let metadata = std::fs::metadata(&target)
        .map_err(|e| format!("ショートカットのリンク先を確認できません: {e}"))?;
    if metadata.is_dir() {
        Ok(Some(target))
    } else if metadata.is_file() {
        Ok(None)
    } else {
        Err("ショートカットのリンク先がファイルまたはフォルダではありません".into())
    }
}
/// A folder named "Name.{CLSID}" (e.g. GodMode) is a shell junction: Explorer shows the
/// CLSID's virtual folder instead of the files inside, so only Explorer can open it.
pub fn is_junction(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    let b = ext.as_bytes();
    b.len() == 38
        && b[0] == b'{'
        && b[37] == b'}'
        && b[1..37].iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}
/// The "explore" verb, not "open": a folder's default verb may belong to another file manager.
pub fn explore(dir: &Path) -> Result<(), String> {
    execute(Some("explore"), dir, None)
}
/// A `shell:` name typed in the path bar (shell:Desktop, shell:Downloads, ...). Some(path):
/// a folder with a path, for the pane. None: a virtual folder (Recycle Bin, This PC) that only
/// Explorer can show, opened there. Anything else is refused: `shell:AppsFolder\<app>` is an
/// app, and opening it would start it.
pub fn shell_folder(name: &str) -> Result<Option<PathBuf>, String> {
    let _ole = Apartment::new()?;
    let item = item(Path::new(name)).map_err(|_| format!("見つかりません: {name}"))?;
    let not_folder = || format!("フォルダではありません: {name}");
    // SAFETY: The interface stays on the STA where it was created.
    if let Ok(path) = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) } {
        // SAFETY: Successful GetDisplayName supplies a NUL-terminated task allocation live during conversion.
        let plain = unsafe { path.to_string() }.ok().map(PathBuf::from);
        // SAFETY: The copied string no longer borrows the allocation owned by this call.
        unsafe { CoTaskMemFree(Some(path.0 as *const _)) };
        if let Some(path) = plain {
            return if path.is_dir() {
                Ok(Some(path))
            } else {
                Err(not_folder())
            };
        }
    }
    // No path: only a virtual folder binds as one.
    // SAFETY: The interface stays on the STA where it was created.
    unsafe { item.BindToHandler::<_, IShellFolder>(None, &BHID_SFObject) }
        .map_err(|_| not_folder())?;
    explore(Path::new(name))?;
    Ok(None)
}
fn execute(verb: Option<&str>, path: &Path, folder: Option<&Path>) -> Result<(), String> {
    let folder = folder.map(wide).transpose()?;
    let path = wide(path)?;
    let verb = verb.map(windows::core::HSTRING::from);
    let _ole = Apartment::new()?;
    // SAFETY: The local OLE apartment and NUL-terminated arguments outlive the synchronous Shell call.
    let result = unsafe {
        ShellExecuteW(
            None,
            verb.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            folder
                .as_ref()
                .map_or(PCWSTR::null(), |f| PCWSTR(f.as_ptr())),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        Err(format!("ShellExecute error {}", result.0 as isize))
    } else {
        Ok(())
    }
}

/// Windows folder picker. Blocks until closed: call on a worker thread. None if cancelled.
pub fn pick_folder(start: Option<&Path>) -> Option<PathBuf> {
    let _ole = Apartment::new().ok()?;
    // SAFETY: The local OLE apartment outlives the dialog and the result is consumed on this thread.
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL).ok()?;
        dialog
            .SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
            .ok()?;
        if let Some(folder) = start.and_then(|s| item(s).ok()) {
            let _ = dialog.SetFolder(&folder);
        }
        dialog.Show(None).ok()?;
        let name = dialog
            .GetResult()
            .ok()?
            .GetDisplayName(SIGDN_FILESYSPATH)
            .ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as *const _));
        path
    }
}

/// Removes the file-drop target winit registers by default. Slint ignores those events,
/// so leaving it would show a copy cursor over the window and then do nothing.
pub fn revoke_drop_target(hwnd: HWND) {
    // SAFETY: The caller is on the UI OLE apartment and passes its registration window.
    let _ = unsafe { RevokeDragDrop(hwnd) };
}
/// Whether the top strip of a window at (x, y) with this width lies on some monitor, so a
/// saved position from an unplugged display does not reopen the window out of reach.
pub fn on_screen(x: i32, y: i32, width: u32) -> bool {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect};
    let strip = RECT {
        left: x,
        top: y,
        right: x.saturating_add(width as i32),
        bottom: y.saturating_add(32),
    };
    // SAFETY: The stack RECT stays readable through the query.
    !unsafe { MonitorFromRect(&strip, MONITOR_DEFAULTTONULL) }.is_invalid()
}
thread_local! {
    // Alt went down and nothing else has happened since.
    static ALT_ALONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    // ...and then came up: a lone Alt tap, taken by take_alt_tap.
    static ALT_TAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Whether the Alt release being handled ends a lone Alt tap. Slint cannot tell: winit also
/// sends a synthetic Alt release when the window loses focus (Alt+Tab away).
pub fn take_alt_tap() -> bool {
    ALT_TAP.with(|t| t.replace(false))
}
pub enum WindowNotice {
    FrameClick,
    Resumed,
    DisplayOn,
    SessionEnding,
    DragWheel(WPARAM, LPARAM),
    DragTask,
    DragRedraw,
}
/// Watches session shutdown, frame clicks, user resume from sleep, and lone Alt taps.
/// Reinstalled for each recreated native window; released at WM_NCDESTROY.
pub fn hook_window(hwnd: HWND, on_notice: Box<dyn Fn(WindowNotice)>) {
    use windows::Win32::System::{Power::*, SystemServices::GUID_SESSION_DISPLAY_STATUS};
    use windows::Win32::UI::WindowsAndMessaging::*;
    struct WindowHook {
        notify: Box<dyn Fn(WindowNotice)>,
        power: Option<HPOWERNOTIFY>,
        display: std::cell::Cell<Option<u32>>,
    }
    impl Drop for WindowHook {
        fn drop(&mut self) {
            if let Some(power) = self.power.take() {
                // SAFETY: Only a successful registration supplies this notification handle, which is removed once.
                let _ = unsafe { UnregisterPowerSettingNotification(power) };
            }
        }
    }
    const VK_MENU: usize = 0x12;
    unsafe extern "system" fn proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        id: usize,
        data: usize,
    ) -> LRESULT {
        let hook_ptr = data as *const WindowHook;
        // SAFETY: SetWindowSubclass stores one Rc strong count for this unique ID.
        // Retain a separate count because notify/DefSubclassProc can destroy the
        // window reentrantly and release the registration's count.
        let hook = unsafe {
            std::rc::Rc::increment_strong_count(hook_ptr);
            std::rc::Rc::from_raw(hook_ptr)
        };
        let repeat = lparam.0 & (1 << 30) != 0;
        match msg {
            WM_QUERYENDSESSION => {
                // Agree immediately; cleanup belongs to the confirmed notification.
                crate::recovery::record(format!(
                    "Windows session end queried; flags={:#x}",
                    lparam.0
                ));
                return LRESULT(1);
            }
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    (hook.notify)(WindowNotice::SessionEnding);
                } else {
                    crate::recovery::checkpoint(
                        "Windows session end cancelled; application continues".into(),
                    );
                }
                return LRESULT(0);
            }
            crate::dnd::TASK_MESSAGE => {
                (hook.notify)(WindowNotice::DragTask);
                return LRESULT(0);
            }
            crate::dnd::REDRAW_MESSAGE => {
                (hook.notify)(WindowNotice::DragRedraw);
                return LRESULT(0);
            }
            crate::dnd::WHEEL_MESSAGE => {
                (hook.notify)(WindowNotice::DragWheel(wparam, lparam));
                return LRESULT(0);
            }
            WM_SYSKEYDOWN if wparam.0 == VK_MENU => {
                if !repeat {
                    ALT_ALONE.set(true);
                }
            }
            WM_SYSKEYUP if wparam.0 == VK_MENU => ALT_TAP.set(ALT_ALONE.replace(false)),
            WM_KEYDOWN | WM_SYSKEYDOWN | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN
            | WM_KILLFOCUS => {
                ALT_ALONE.set(false);
                ALT_TAP.set(false);
            }
            // Before the default handling: a title bar press enters the modal move loop there.
            WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN | WM_NCMBUTTONDOWN => {
                ALT_ALONE.set(false);
                (hook.notify)(WindowNotice::FrameClick);
            }
            WM_POWERBROADCAST
                if wparam.0 == PBT_APMRESUMESUSPEND as usize
                    || wparam.0 == PBT_APMRESUMEAUTOMATIC as usize =>
            {
                (hook.notify)(WindowNotice::Resumed);
            }
            WM_POWERBROADCAST if wparam.0 == PBT_POWERSETTINGCHANGE as usize && lparam.0 != 0 => {
                // The message may also be sent by another application. Copy only
                // the fixed header and DWORD payload before interpreting them.
                const DATA: usize = std::mem::offset_of!(POWERBROADCAST_SETTING, Data);
                let mut setting = [0; DATA + 4];
                if copy_process_bytes(lparam.0 as *const _, &mut setting)
                    && setting[..4] == GUID_SESSION_DISPLAY_STATUS.data1.to_le_bytes()
                    && setting[4..6] == GUID_SESSION_DISPLAY_STATUS.data2.to_le_bytes()
                    && setting[6..8] == GUID_SESSION_DISPLAY_STATUS.data3.to_le_bytes()
                    && setting[8..16] == GUID_SESSION_DISPLAY_STATUS.data4
                    && setting[16..DATA] == 4u32.to_le_bytes()
                {
                    let state = u32::from_le_bytes(setting[DATA..].try_into().unwrap());
                    let previous = hook.display.replace(Some(state));
                    crate::recovery::record(format!(
                        "session display state: {previous:?} -> {state}; hwnd={hwnd:?}"
                    ));
                    // Registration sends an initial state too. Ignore it to avoid a
                    // recreate/register/initial-notification recovery loop.
                    if display_became_on(previous, state) {
                        (hook.notify)(WindowNotice::DisplayOn);
                    }
                }
            }
            WM_NCDESTROY => {
                // SAFETY: this is the registered window, procedure and ID. Release
                // its count only after the registration can no longer call proc.
                unsafe {
                    if RemoveWindowSubclass(hwnd, Some(proc), id).as_bool() {
                        drop(std::rc::Rc::from_raw(hook_ptr));
                    }
                }
            }
            _ => {}
        }
        // SAFETY: The current subclass callback forwards the original message arguments.
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }
    // SAFETY: The recipient is the UI window handle and the setting GUID is static.
    let power = unsafe {
        RegisterPowerSettingNotification(
            HANDLE(hwnd.0),
            &GUID_SESSION_DISPLAY_STATUS,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
    };
    if let Err(error) = &power {
        crate::recovery::record(format!("display notification registration failed: {error}"));
    }
    let data = std::rc::Rc::into_raw(std::rc::Rc::new(WindowHook {
        notify: on_notice,
        power: power.ok(),
        display: std::cell::Cell::new(None),
    }));
    // SAFETY: the window belongs to the current UI thread. The raw Rc count
    // stays with this registration until removal; its address makes the ID unique.
    if !unsafe { SetWindowSubclass(hwnd, Some(proc), data as usize, data as usize) }.as_bool() {
        // SAFETY: registration failed, so the raw strong count is still ours.
        unsafe {
            drop(std::rc::Rc::from_raw(data));
        }
        crate::recovery::record("native window hook installation failed".into());
    }
}
fn display_became_on(previous: Option<u32>, state: u32) -> bool {
    matches!(previous, Some(0 | 2)) && state == 1
}
/// Dark title bar to match the dark theme (ignored on Windows versions without it).
pub fn dark_title_bar(hwnd: HWND) {
    use windows::{
        Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
        core::BOOL,
    };
    let on = BOOL(1);
    // SAFETY: The DWM attribute expects a BOOL and is given its exact byte size.
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &on as *const BOOL as *const _,
            std::mem::size_of::<BOOL>() as u32,
        )
    };
    // The window already exists: redraw the frame so the change shows immediately.
    use windows::Win32::UI::WindowsAndMessaging::*;
    // SAFETY: SetWindowPos takes handles, coordinates and flags by value.
    let _ = unsafe {
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
}

/// Slint only sets the small icon (scaled from a PNG); use the exe's multi-size icon
/// resource (build.rs) for both so the taskbar and Alt+Tab get crisp sizes too.
pub fn window_icon(hwnd: HWND) {
    use windows::Win32::{System::LibraryLoader::GetModuleHandleW, UI::WindowsAndMessaging::*};
    // SAFETY: None selects the loaded main executable module; the returned handle is borrowed.
    let Ok(module) = (unsafe { GetModuleHandleW(None) }) else {
        return;
    };
    for (kind, cx, cy) in [
        (ICON_BIG, SM_CXICON, SM_CYICON),
        (ICON_SMALL, SM_CXSMICON, SM_CYSMICON),
    ] {
        // SAFETY: The module contains the numeric icon resource, loaded with shared ownership.
        let icon = unsafe {
            LoadImageW(
                Some(module.into()),
                PCWSTR(1 as _),
                IMAGE_ICON,
                GetSystemMetrics(cx),
                GetSystemMetrics(cy),
                LR_DEFAULTCOLOR,
            )
        };
        // Leaving the handle alive is fine: the window lives until the process exits.
        if let Ok(icon) = icon {
            // SAFETY: WM_SETICON borrows the icon. This loaded handle is retained for process lifetime.
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(kind as usize)),
                    Some(LPARAM(icon.0 as isize)),
                )
            };
        }
    }
}

/// Watches one folder (not its subtree). Dropping it stops the watcher thread.
pub struct Watch {
    stop: Arc<OwnedHandle>,
    alive: Arc<AtomicBool>,
}
impl Watch {
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}
struct WatchLife(Arc<AtomicBool>);
impl Drop for WatchLife {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: The Arc keeps the kernel event open during the signal.
        let _ = unsafe { SetEvent(HANDLE(self.stop.as_raw_handle())) };
    }
}
/// Calls `changed` after a burst of changes settles (250 ms quiet, at most 1 s while busy).
/// The handle is opened on the watcher thread, so a slow share never blocks the UI.
pub fn watch(dir: PathBuf, changed: impl Fn() + Send + 'static) -> Option<Watch> {
    let path = dir;
    let dir = wide(&path).ok()?;
    // SAFETY: no optional pointers are supplied. A new event is an owned
    // kernel handle that OwnedHandle closes after the last Arc is released.
    let stop = Arc::new(unsafe {
        OwnedHandle::from_raw_handle(CreateEventW(None, true, false, None).ok()?.0)
    });
    let thread_stop = stop.clone();
    let alive = Arc::new(AtomicBool::new(true));
    let life = WatchLife(alive.clone());
    std::thread::spawn(move || {
        let _life = life;
        if !wsl_running(&path).unwrap_or(false)
            // SAFETY: The worker retains its Arc throughout the wait.
            || unsafe { WaitForSingleObject(HANDLE(thread_stop.as_raw_handle()), 0) } == WAIT_OBJECT_0
        {
            return;
        }
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            // Attribute edits (e.g. in the Explorer properties dialog) touch no other field.
            | FILE_NOTIFY_CHANGE_ATTRIBUTES;
        let Ok(change) =
            // SAFETY: dir is NUL-terminated and stays alive through registration.
            (unsafe { FindFirstChangeNotificationW(PCWSTR(dir.as_ptr()), false, filter) })
        else {
            return;
        };
        let handles = [change, HANDLE(thread_stop.as_raw_handle())];
        'outer: loop {
            // SAFETY: The notification handle and the Arc-owned event stay open throughout the wait.
            if unsafe { WaitForMultipleObjects(&handles, false, INFINITE) } != WAIT_OBJECT_0 {
                break;
            }
            let first = Instant::now();
            loop {
                // SAFETY: The worker owns the open change notification handle until the loop exits.
                if unsafe { FindNextChangeNotification(change) }.is_err() {
                    break 'outer;
                }
                // SAFETY: Neither wait handle is closed before this timed wait returns.
                let waited = unsafe { WaitForMultipleObjects(&handles, false, 250) };
                if waited == WAIT_TIMEOUT || first.elapsed() > Duration::from_secs(1) {
                    break;
                }
                if waited != WAIT_OBJECT_0 {
                    break 'outer;
                }
            }
            changed();
        }
        // SAFETY: Only the worker owns this successful notification registration and all its waits have ended.
        let _ = unsafe { FindCloseChangeNotification(change) };
    });
    Some(Watch { stop, alive })
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "Opens the Windows font viewer on the desktop"]
    fn open_installed_font() {
        let windows = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        super::open(&windows.join(r"Fonts\arial.ttf")).unwrap();
    }

    #[test]
    fn display_registration_does_not_trigger_rebuild_loop() {
        assert!(!super::display_became_on(None, 1));
        assert!(!super::display_became_on(Some(1), 1));
        assert!(!super::display_became_on(Some(1), 0));
        assert!(super::display_became_on(Some(0), 1));
        assert!(super::display_became_on(Some(2), 1));
    }
    #[test]
    fn path_extent_failure_is_not_a_short_tree() {
        let root = std::env::temp_dir().join(format!("enyfile-reach-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let missing = root.join("missing");
        assert!(super::reach(&missing, super::SHELL_MAX).is_err());
        std::fs::write(root.join("file"), b"x").unwrap();
        assert!(super::reach(&root.join("file"), super::SHELL_MAX).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    use super::*;
    #[test]
    fn folder_shortcuts_are_inspected_without_executing_arguments() {
        let _ole = Apartment::new().unwrap();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("enyfile-links-{}-{stamp}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let folder = dir.join("日本語 & folder; $(test)");
        std::fs::create_dir(&folder).unwrap();
        let file = dir.join("ordinary.txt");
        std::fs::write(&file, "test").unwrap();
        let make_link = |name: &str, target: &Path| {
            let path = dir.join(name);
            // SAFETY: The test owns an STA and passes live, NUL-terminated shortcut file and target paths.
            unsafe {
                let link: IShellLinkW =
                    CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
                link.SetPath(PCWSTR(wide(target).unwrap().as_ptr()))
                    .unwrap();
                link.SetArguments(w!("/c echo must-not-run > unexpected.txt"))
                    .unwrap();
                link.SetWorkingDirectory(PCWSTR(wide(&dir).unwrap().as_ptr()))
                    .unwrap();
                link.cast::<IPersistFile>()
                    .unwrap()
                    .Save(PCWSTR(wide(&path).unwrap().as_ptr()), true)
                    .unwrap();
            }
            path
        };
        let folder_link = make_link("folder.LNK", &folder);
        let before = std::fs::read(&folder_link).unwrap();
        let target = shortcut_folder(&folder_link)
            .unwrap()
            .expect("folder shortcut target");
        // GetPath can expand 8.3 aliases (CI's RUNNER~1 temp path) to long names.
        // Compare the filesystem paths after canonicalization, not their spelling.
        assert_eq!(
            std::fs::canonicalize(target).unwrap(),
            std::fs::canonicalize(&folder).unwrap()
        );
        assert_eq!(std::fs::read(&folder_link).unwrap(), before);
        let file_link = make_link("file.lnk", &file);
        assert_eq!(shortcut_folder(&file_link).unwrap(), None);
        std::fs::remove_dir(&folder).unwrap();
        assert!(
            shortcut_folder(&folder_link).is_err(),
            "missing folders must not fall through to execution"
        );
        let broken = dir.join("broken.lnk");
        std::fs::write(&broken, "not a shortcut").unwrap();
        assert!(shortcut_folder(&broken).is_err());
        assert!(!dir.join("unexpected.txt").exists());
        for path in [folder_link, file_link, file, broken] {
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn shortcut_targets_reject_non_filesystem_names() {
        for name in [
            "",
            "relative",
            r"C:relative",
            r"\rooted",
            "shell:Desktop",
            "https://example.com",
            r"\\.\pipe\enyfile",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1",
            r"\\?\UNC\.\pipe\enyfile",
        ] {
            assert!(shortcut_target_folder(Path::new(name)).is_err(), "{name}");
        }
    }
    #[test]
    fn wsl_paths_and_running_names() {
        for path in [
            r"\\wsl$\Ubuntu\home\tt",
            r"\\wsl.localhost\Ubuntu\",
            r"\\?\UNC\wsl.localhost\Ubuntu\home",
            r"//WSL.LOCALHOST/Ubuntu/home",
        ] {
            assert_eq!(wsl_distribution(Path::new(path)).as_deref(), Some("Ubuntu"));
        }
        for path in [
            r"C:\wsl$\Ubuntu",
            r"\\server\Ubuntu",
            r"\\wsl.localhost\",
            r"\\wsl.localhost.example\Ubuntu",
        ] {
            assert_eq!(wsl_distribution(Path::new(path)), None);
        }
        let expected = vec!["Ubuntu", "Debian"];
        assert_eq!(
            running_wsl_names(b"Ubuntu\r\nDebian\r\n").unwrap(),
            expected
        );
        let wide: Vec<_> = "\u{feff}Ubuntu\r\nDebian\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(running_wsl_names(&wide).unwrap(), expected);
        assert!(running_wsl_names(b"").unwrap().is_empty());
        assert!(running_wsl_names(&[0xff, 0xfe, 0]).is_err());
    }
    #[test]
    fn failed_watch_is_not_alive() {
        let path =
            std::env::temp_dir().join(format!("enyfile-absent-watch-{}", std::process::id()));
        assert!(!path.exists());
        let watch = watch(path, || {}).unwrap();
        let started = Instant::now();
        while watch.is_alive() && started.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !watch.is_alive(),
            "failed watcher must release its live state"
        );
    }
    #[test]
    fn rename_removes_leading_space() {
        let root =
            std::env::temp_dir().join(format!("enyfile-rename-space-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join(" Folder");
        let target = root.join("Folder");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("keep.txt"), "contents").unwrap();
        let result = rename(&source, "Folder", &mut Default::default());
        let renamed = target.join("keep.txt").is_file() && !source.exists();
        // A real collision must fail without replacing either folder.
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("source.txt"), "source").unwrap();
        let collision = rename(&source, "Folder", &mut Default::default());
        let preserved = source.join("source.txt").is_file() && target.join("keep.txt").is_file();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(result.is_ok() && renamed, "rename result: {result:?}");
        assert!(
            collision.is_err() && preserved,
            "existing folders must not be replaced"
        );
    }
    #[test]
    fn shell_names() {
        let windows = system_dir()
            .parent()
            .unwrap()
            .to_string_lossy()
            .to_lowercase();
        for name in ["shell:Windows", "SHELL:windows"] {
            let path = shell_folder(name).unwrap().unwrap();
            assert_eq!(path.to_string_lossy().to_lowercase(), windows, "{name}");
        }
        // An app is not a folder: refused, never started.
        assert!(
            shell_folder(r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App")
                .is_err()
        );
        assert!(shell_folder("shell:NoSuchFolder").is_err());
    }
    #[test]
    fn junction_names() {
        assert!(is_junction(Path::new(
            r"D:\ProgramFiles\GodMode.{ED7BA470-8E54-465E-825C-99712043E01C}"
        )));
        assert!(is_junction(Path::new(
            r"C:\x\.{ed7ba470-8e54-465e-825c-99712043e01c}"
        )));
        assert!(!is_junction(Path::new(
            r"C:\x\GodMode.{ED7BA470-8E54-465E-825C-99712043E01}"
        )));
        assert!(!is_junction(Path::new(
            r"C:\x\GodMode.{ED7BA470x8E54-465E-825C-99712043E01C}"
        )));
        assert!(!is_junction(Path::new(
            r"C:\x\{ED7BA470-8E54-465E-825C-99712043E01C}"
        )));
        assert!(!is_junction(Path::new(r"C:\x\notes.txt")));
    }
    #[test]
    fn hdrop_layout_and_prefix_stripping() {
        let bytes = hdrop_bytes(&[
            PathBuf::from(r"\\?\C:\demo\日本語_😀.txt"),
            PathBuf::from(r"\\?\UNC\server\share\a.txt"),
        ])
        .unwrap();
        let wide: Vec<u16> = bytes[20..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        let text = String::from_utf16(&wide).unwrap();
        assert_eq!(
            text,
            "C:\\demo\\日本語_😀.txt\0\\\\server\\share\\a.txt\0\0"
        );
    }
    /// Audit #6: a CF_HDROP block from another process is checked before DragQueryFileW.
    #[test]
    fn process_byte_copy_checks_the_source_range() {
        let source = [7u8, 11, 13, 17];
        let mut bytes = [0; 4];
        assert!(copy_process_bytes(source.as_ptr().cast(), &mut bytes));
        assert_eq!(bytes, source);
        assert!(!copy_process_bytes(std::ptr::null(), &mut bytes));
    }

    #[test]
    fn hdrop_blocks_are_checked() {
        let good = hdrop_bytes(&[PathBuf::from(r"C:\a.txt"), PathBuf::from(r"C:\b")]).unwrap();
        assert!(hdrop_valid(&good));
        assert!(hdrop_valid(&hdrop_bytes(&[]).unwrap()));
        assert!(!hdrop_valid(&good[..good.len() - 2]), "no double NUL");
        assert!(!hdrop_valid(&good[..19]), "short header");
        let mut beyond = good.clone();
        beyond[..4].copy_from_slice(&(good.len() as u32 + 2).to_le_bytes());
        assert!(!hdrop_valid(&beyond), "list starts past the end");
        let mut inside = good.clone();
        inside[..4].copy_from_slice(&4u32.to_le_bytes());
        assert!(!hdrop_valid(&inside), "list overlaps the header");
        let mut unaligned = good.clone();
        unaligned.insert(20, 0);
        unaligned[..4].copy_from_slice(&21u32.to_le_bytes());
        assert!(!hdrop_valid(&unaligned), "unaligned UTF-16 list");
        let mut partial = good.clone();
        partial.push(0);
        assert!(!hdrop_valid(&partial), "partial UTF-16 code unit");
        // ANSI lists (fWide = 0) end with two zero bytes.
        let mut ansi = good[..20].to_vec();
        ansi[16..20].copy_from_slice(&0u32.to_le_bytes());
        ansi.extend_from_slice(b"C:\\a.txt\0\0");
        assert!(hdrop_valid(&ansi));
        assert!(!hdrop_valid(&ansi[..ansi.len() - 1]));
    }
    #[test]
    fn os_path_refuses_names_win32_would_change() {
        for ok in [
            r"\\?\C:\a\b.txt",
            r"\\?\UNC\server\share\a.b",
            r"C:\plain\victim.",
            r"\\?\C:\a\console.txt",
            r"\\?\C:\COM10",
            r"\\?\C:\COM¹0.txt",
        ] {
            assert!(os_path(Path::new(ok)).is_ok(), "{ok}");
        }
        assert_eq!(
            os_path(Path::new(r"\\?\UNC\s\share\a")).unwrap(),
            Path::new(r"\\s\share\a")
        );
        for bad in [
            r"\\?\C:\a\victim.",
            r"\\?\C:\a\victim ",
            r"\\?\C:\a.\b.txt",
            r"\\?\C:\a\nul.txt",
            r"\\?\C:\a\Com1",
            r"\\?\C:\a\lpt² .log",
            r"\\?\C:\a\CONOUT$",
            r"\\?\C:\a\..\b",
            r"\\?\UNC\server\share\x.",
        ] {
            let error = os_path(Path::new(bad)).unwrap_err();
            assert!(
                error.starts_with("Windows の通常のパスでは扱えない名前です"),
                "{bad}"
            );
        }
        assert!(hdrop_bytes(&[PathBuf::from(r"\\?\C:\a\victim.")]).is_err());
    }
    /// Audit #2: deleting `victim.` must not delete its neighbour `victim`.
    #[test]
    fn trailing_dot_never_reaches_the_neighbour() {
        let root = std::env::temp_dir().join(format!("enyfile-shell-dot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let (victim, dotted) = (root.join("victim"), root.join("victim."));
        std::fs::write(&victim, "keep me").unwrap();
        std::fs::write(&dotted, "junk").unwrap();
        let _ole = Apartment::new().unwrap();
        assert!(item(&dotted).is_err());
        let plan = crate::paste::Plan {
            replacements: vec![crate::paste::Replacement {
                path: dotted.clone(),
                id: crate::pathid::ident(&dotted).unwrap(),
            }],
            ..Default::default()
        };
        assert!(
            transfer(&plan, None, &mut Default::default())
                .unwrap_err()
                .contains("victim.")
        );
        let copy = crate::paste::Plan {
            ops: vec![crate::paste::Op {
                source: dotted.clone(),
                dir: root.join("out"),
                name: None,
                fresh: true,
                overwrites: None,
            }],
            ..Default::default()
        };
        assert!(transfer(&copy, None, &mut Default::default()).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
        assert_eq!(std::fs::read_to_string(&dotted).unwrap(), "junk");
        let _ = std::fs::remove_file(&dotted);
        let _ = std::fs::remove_dir_all(&root);
    }
    fn tree(tag: &str, files: &[&str]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("enyfile-shell-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, file).unwrap();
        }
        root
    }

    #[test]
    fn delete_callbacks_query_only_the_failed_item_in_their_operation() {
        use std::{ffi::c_void, sync::atomic::AtomicUsize};
        use windows::{
            Win32::System::SystemServices::SFGAO_FLAGS,
            core::{GUID, PWSTR, Ref},
        };

        #[windows::core::implement(IShellItem)]
        struct ObservedItem(Arc<AtomicUsize>);

        impl IShellItem_Impl for ObservedItem_Impl {
            fn BindToHandler(
                &self,
                _: Ref<IBindCtx>,
                _: *const GUID,
                _: *const GUID,
                _: *mut *mut c_void,
            ) -> windows::core::Result<()> {
                Err(E_NOTIMPL.into())
            }
            fn GetParent(&self) -> windows::core::Result<IShellItem> {
                Err(E_NOTIMPL.into())
            }
            fn GetDisplayName(&self, _: SIGDN) -> windows::core::Result<PWSTR> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(E_NOTIMPL.into())
            }
            fn GetAttributes(&self, _: SFGAO_FLAGS) -> windows::core::Result<SFGAO_FLAGS> {
                Err(E_NOTIMPL.into())
            }
            fn Compare(&self, _: Ref<IShellItem>, _: u32) -> windows::core::Result<i32> {
                Err(E_NOTIMPL.into())
            }
        }

        let item = || {
            let queries = Arc::new(AtomicUsize::new(0));
            let shell_item: IShellItem = ObservedItem(queries.clone()).into();
            (shell_item, queries)
        };
        let delete_sink = || {
            let missed = Arc::new(AtomicBool::new(false));
            let sink: IFileOperationProgressSink = OperationProgress {
                missed: missed.clone(),
                deleting: Some(DeleteProgress {
                    operation: std::thread::current().id(),
                    confirmed: Box::new(|| {}),
                }),
                ..Default::default()
            }
            .into();
            (sink, missed)
        };
        let (deleted, deleted_queries) = item();
        let (locked, locked_queries) = item();
        let (first, first_missed) = delete_sink();
        let (second, second_missed) = delete_sink();

        // SAFETY: all items and sinks stay alive for their synchronous callbacks.
        unsafe {
            first.PreDeleteItem(0, &deleted).unwrap();
            second.PreDeleteItem(0, &locked).unwrap();
            first
                .PostDeleteItem(0, &deleted, S_OK, None::<&IShellItem>)
                .unwrap();
            assert_eq!(locked_queries.load(Ordering::Relaxed), 0);
            second
                .PostDeleteItem(
                    0,
                    &locked,
                    COPYENGINE_E_SHARING_VIOLATION_SRC,
                    None::<&IShellItem>,
                )
                .unwrap();
        }
        assert_eq!(deleted_queries.load(Ordering::Relaxed), 0);
        assert_eq!(locked_queries.load(Ordering::Relaxed), 1);
        assert!(!first_missed.load(Ordering::Relaxed));
        assert!(second_missed.load(Ordering::Relaxed));
    }

    #[test]
    fn delete_reports_partial_success_and_keeps_the_locked_item() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = tree(
            "delete-partial",
            &["selected/a-free.txt", "selected/z-held.txt", "outside.txt"],
        );
        let selected = root.join("selected");
        let held_path = selected.join("z-held.txt");
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .open(&held_path)
            .unwrap();
        let flags = FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT;
        let confirmed = Arc::new(AtomicBool::new(false));
        let callback = confirmed.clone();
        let mut changes = crate::ChangedFolders::default();
        let partial = delete_inner(
            std::slice::from_ref(&selected),
            flags,
            move || {
                assert!(!callback.swap(true, Ordering::Relaxed));
            },
            &mut changes,
        );
        assert!(changes.affects(&root));
        assert!(changes.affects(&selected));
        assert!(changes.affects_search(&selected));
        assert!(!changes.affects(&root.join("unrelated")));
        assert_eq!(partial, Ok(true));
        assert!(confirmed.load(Ordering::Relaxed));
        assert!(!selected.join("a-free.txt").exists());
        assert_eq!(std::fs::read(&held_path).unwrap(), b"selected/z-held.txt");

        drop(held);
        assert_eq!(
            delete_inner(
                std::slice::from_ref(&selected),
                flags,
                || {},
                &mut Default::default()
            ),
            Ok(false)
        );
        assert!(!selected.exists());
        assert_eq!(
            std::fs::read(root.join("outside.txt")).unwrap(),
            b"outside.txt"
        );
        let mut changes = crate::ChangedFolders::default();
        assert!(
            delete_inner(
                &[root.join("outside.txt.")],
                flags,
                || {
                    panic!("invalid path must fail before deletion");
                },
                &mut changes
            )
            .is_err()
        );
        assert!(root.join("outside.txt").is_file());
        assert!(!changes.affects(&root));
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn naming_reports_the_actual_parent() {
        use crate::{NameKind, run_naming};

        let root = tree("naming-changes", &[r"nested\old.txt", r"other\keep.txt"]);
        let nested = root.join("nested");
        for (kind, name) in [
            (NameKind::Rename(nested.join("old.txt")), "renamed.txt"),
            (NameKind::NewFile, "created.txt"),
            (NameKind::NewFolder, "folder"),
        ] {
            let (result, changes) = run_naming(kind, &nested, name);
            assert!(result.unwrap().exists());
            assert!(changes.affects(&nested));
            assert!(changes.affects_search(&root));
            assert!(!changes.affects(&root));
            assert!(!changes.affects(&root.join("other")));
        }
        assert!(!nested.join("old.txt").exists());
        let (result, changes) = run_naming(NameKind::NewFile, &nested, "created.txt");
        assert!(result.is_err());
        assert!(changes.folders.is_empty());
        assert!(!changes.unknown_sources);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn renaming_a_junction_invalidates_its_path_without_refreshing_its_target() {
        use crate::{NameKind, run_naming};

        let root = tree("rename-junction-changes", &[r"target\nested\keep.txt"]);
        let link = root.join("junction");
        let target = root.join("target");
        let created = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        assert!(created.status.success());
        let (result, changes) = run_naming(NameKind::Rename(link.clone()), &root, "renamed");
        let renamed = result.unwrap();
        assert!(changes.affects(&root));
        assert!(changes.invalidates(&link.join("nested")));
        assert!(changes.affects_search(&link.join("nested")));
        assert!(!changes.affects(&target));
        assert!(!changes.affects_search(&target));
        assert!(target.join(r"nested\keep.txt").exists());
        std::fs::remove_dir(renamed.as_ref()).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
    // Include directories and exact bytes: an unexpected deletion or write must be visible.
    fn snapshot(root: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
        fn walk(
            root: &Path,
            dir: &Path,
            out: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
        ) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let directory = path.is_dir();
                out.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    if directory {
                        None
                    } else {
                        Some(std::fs::read(&path).unwrap())
                    },
                );
                if directory {
                    walk(root, &path, out);
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    #[test]
    fn cancelled_batch_preserves_every_file() {
        for moved in [false, true] {
            let root = tree(
                &format!("cancel-batch-{moved}"),
                &[
                    r"src\fresh.txt",
                    r"src\A\new.txt",
                    r"src\conflict.txt",
                    r"dst\A\old.txt",
                    r"dst\conflict.txt",
                    r"unrelated\keep.txt",
                ],
            );
            let before = snapshot(&root);
            let mut questions = 0;
            let result = crate::paste::plan(
                &[
                    root.join(r"src\fresh.txt"),
                    root.join(r"src\A"),
                    root.join(r"src\conflict.txt"),
                ],
                &root.join("dst"),
                moved,
                &mut |q| {
                    questions += 1;
                    (
                        if q.kind == crate::paste::Kind::Folder {
                            crate::paste::Answer::Replace
                        } else {
                            crate::paste::Answer::Cancel
                        },
                        false,
                    )
                },
            )
            .unwrap();
            assert!(result.is_none());
            assert_eq!(questions, 2);
            assert_eq!(snapshot(&root), before);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn destination_change_refuses_the_entire_batch() {
        let _ole = Apartment::new().unwrap();
        for moved in [false, true] {
            for overwrite in [false, true] {
                let root = tree(
                    &format!("changed-batch-{moved}-{overwrite}"),
                    &[
                        r"src\A\new.txt",
                        r"src\file.txt",
                        r"dst\A\old.txt",
                        r"unrelated\keep.txt",
                    ],
                );
                let target = root.join(r"dst\file.txt");
                if overwrite {
                    std::fs::write(&target, b"confirmed").unwrap();
                }
                let plan = crate::paste::plan(
                    &[root.join(r"src\A"), root.join(r"src\file.txt")],
                    &root.join("dst"),
                    moved,
                    &mut |q| {
                        (
                            if q.kind == crate::paste::Kind::Folder {
                                crate::paste::Answer::Replace
                            } else {
                                crate::paste::Answer::Overwrite
                            },
                            false,
                        )
                    },
                )
                .unwrap()
                .unwrap();
                assert_eq!(plan.replacements.len(), 1);
                std::fs::write(&target, b"another application's data").unwrap();
                let before = snapshot(&root);
                let mut changes = crate::ChangedFolders::default();
                assert!(
                    transfer(&plan, None, &mut changes)
                        .unwrap_err()
                        .contains("変わった")
                );
                assert!(changes.folders.is_empty());
                assert!(!changes.unknown_sources);
                assert_eq!(snapshot(&root), before);
                std::fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn merged_move_keeps_skipped_source_and_unrelated_data() {
        let _ole = Apartment::new().unwrap();
        let root = tree(
            "merge-skip-data",
            &[
                r"src\A\fresh.txt",
                r"src\A\keep.txt",
                r"dst\A\keep.txt",
                r"dst\A\unrelated.txt",
                r"unrelated\keep.txt",
            ],
        );
        std::fs::write(root.join(r"src\A\keep.txt"), b"source version").unwrap();
        std::fs::write(root.join(r"dst\A\keep.txt"), b"destination version").unwrap();
        let before = snapshot(&root);
        let plan = crate::paste::plan(&[root.join(r"src\A")], &root.join("dst"), true, &mut |q| {
            (
                if q.kind == crate::paste::Kind::Folder {
                    crate::paste::Answer::Merge
                } else {
                    crate::paste::Answer::Skip
                },
                false,
            )
        })
        .unwrap()
        .unwrap();
        let destinations = PasteDestinations::new(&root.join("dst"));
        let mut changes = crate::ChangedFolders::default();
        let done = transfer(&plan, Some(&destinations), &mut changes).unwrap();
        assert!(changes.affects(&root.join(r"src\A")));
        assert!(changes.affects(&root.join(r"dst\A")));
        assert!(!changes.affects(&root.join("unrelated")));
        assert!(!done.aborted && !done.missed && done.kept.is_empty());
        assert_eq!(destinations.take(), HashSet::from(["A".into()]));
        plan.remove_emptied();
        let mut expected = before;
        let moved = expected.remove(Path::new(r"src\A\fresh.txt")).unwrap();
        expected.insert(PathBuf::from(r"dst\A\fresh.txt"), moved);
        assert_eq!(snapshot(&root), expected);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn replace_plan(root: &Path) -> crate::paste::Plan {
        let mut ask = |_: crate::paste::Question| (crate::paste::Answer::Replace, false);
        crate::paste::plan(
            &[root.join(r"src\Folder")],
            &root.join("dst"),
            false,
            &mut ask,
        )
        .unwrap()
        .unwrap()
    }
    #[test]
    fn backup_cannot_become_a_move_destination() {
        let _ole = Apartment::new().unwrap();
        let root = tree(
            "backup-collision",
            &[
                r"src\Folder\new",
                r"src\Folder~enyfile-old\keep",
                r"dst\Folder\old",
            ],
        );
        let before = snapshot(&root);
        let plan = crate::paste::plan(
            &[
                root.join(r"src\Folder"),
                root.join(r"src\Folder~enyfile-old"),
            ],
            &root.join("dst"),
            true,
            &mut |_| (crate::paste::Answer::Replace, false),
        )
        .unwrap()
        .unwrap();
        assert!(plan.verify().is_ok());
        assert!(transfer(&plan, None, &mut Default::default()).is_err());
        assert_eq!(snapshot(&root), before);
        std::fs::remove_dir_all(root).unwrap();
    }
    /// Audit #3: the replaced folder is deleted only after the paste succeeded.
    #[test]
    fn replace_deletes_the_old_folder_last() {
        let root = tree("replace", &[r"src\Folder\new.txt", r"dst\Folder\old.txt"]);
        let _ole = Apartment::new().unwrap();
        let plan = replace_plan(&root);
        assert_eq!(plan.replacements.len(), 1);
        assert_eq!(plan.replacements[0].path, root.join(r"dst\Folder"));
        let done = transfer(&plan, None, &mut Default::default()).unwrap();
        assert!(!done.aborted && done.kept.is_empty());
        assert_eq!(names(&root.join("dst")), ["Folder"]);
        assert_eq!(names(&root.join(r"dst\Folder")), ["new.txt"]);
        assert_eq!(names(&root.join(r"src\Folder")), ["new.txt"]);
        // A paste that fails gives the replaced folder its name back.
        std::fs::write(root.join(r"src\Folder\new.txt"), "newer").unwrap();
        let mut failing = replace_plan(&root);
        failing.ops.push(crate::paste::Op {
            source: root.join("missing"),
            dir: root.join("dst"),
            name: None,
            fresh: false,
            overwrites: None,
        });
        let mut changes = crate::ChangedFolders::default();
        assert!(transfer(&failing, None, &mut changes).is_err());
        assert!(changes.subtrees.is_empty()); // Rejected before execution.
        assert_eq!(names(&root.join("dst")), ["Folder"]);
        assert_eq!(
            std::fs::read_to_string(root.join(r"dst\Folder\new.txt")).unwrap(),
            r"src\Folder\new.txt"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    /// Audit #1 after #3: Folder\Folder replaces Folder (contents one level up), taken from
    /// where Folder was set aside; a failure puts everything back.
    #[test]
    fn replace_with_a_folder_inside_it() {
        let root = tree(
            "nested",
            &[
                r"c\Folder\outer.txt",
                r"c\Folder\Folder\inner.txt",
                r"m\Folder\outer.txt",
                r"m\Folder\Folder\inner.txt",
            ],
        );
        let _ole = Apartment::new().unwrap();
        let nested_plan = |dir: &str, moved: bool| {
            let source = shell_path(&root.join(dir).join(r"Folder\Folder"));
            let mut ask = |_: crate::paste::Question| (crate::paste::Answer::Replace, false);
            crate::paste::plan(&[source], &root.join(dir), moved, &mut ask)
                .unwrap()
                .unwrap()
        };
        let mut failing = nested_plan("c", false);
        failing.ops.push(crate::paste::Op {
            source: root.join("missing"),
            dir: root.join("c"),
            name: None,
            fresh: false,
            overwrites: None,
        });
        assert!(transfer(&failing, None, &mut Default::default()).is_err());
        assert_eq!(names(&root.join("c")), ["Folder"]);
        assert_eq!(names(&root.join(r"c\Folder")), ["Folder", "outer.txt"]);
        for (dir, moved) in [("c", false), ("m", true)] {
            let done = transfer(&nested_plan(dir, moved), None, &mut Default::default()).unwrap();
            assert!(!done.aborted && done.kept.is_empty(), "{dir}");
            assert_eq!(names(&root.join(dir)), ["Folder"], "{dir}");
            assert_eq!(
                names(&root.join(dir).join("Folder")),
                ["inner.txt"],
                "{dir}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
    /// Stopped before the copy engine runs: every replaced folder keeps its name and its
    /// contents, and nothing is pasted.
    #[test]
    fn replace_stopped_early_changes_nothing() {
        let root = tree(
            "stopped",
            &[
                r"src\A\new-a.txt",
                r"src\B\new-b.txt",
                r"dst\A\old-a.txt",
                r"dst\B\old-b.txt",
            ],
        );
        let _ole = Apartment::new().unwrap();
        let plan = || {
            let mut ask = |_: crate::paste::Question| (crate::paste::Answer::Replace, false);
            crate::paste::plan(
                &[root.join(r"src\A"), root.join(r"src\B")],
                &root.join("dst"),
                false,
                &mut ask,
            )
            .unwrap()
            .unwrap()
        };
        let unchanged = || {
            assert_eq!(names(&root.join("dst")), ["A", "B"]);
            assert_eq!(names(&root.join(r"dst\A")), ["old-a.txt"]);
            assert_eq!(names(&root.join(r"dst\B")), ["old-b.txt"]);
        };
        // B cannot be set aside (a file inside held open): A, already aside, comes back.
        let first = plan();
        assert_eq!(first.replacements.len(), 2);
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::File::options()
                .read(true)
                .share_mode(0)
                .open(root.join(r"dst\B\old-b.txt"))
                .unwrap()
        };
        let mut changes = crate::ChangedFolders::default();
        let error = transfer(&first, None, &mut changes).unwrap_err();
        drop(held);
        assert!(changes.invalidates(&root.join(r"dst\A\nested")));
        assert!(changes.affects_search(&root.join(r"dst\B")));
        assert!(!changes.invalidates(&root.join(r"src\A")));
        assert!(
            error.contains("退避できません") && !error.contains("残っています"),
            "{error}"
        );
        unchanged();
        // B swapped for another folder after the user answered: refused before any rename.
        let second = plan();
        std::fs::remove_dir_all(root.join(r"dst\B")).unwrap();
        std::fs::create_dir(root.join(r"dst\B")).unwrap();
        std::fs::write(root.join(r"dst\B\old-b.txt"), "someone else's").unwrap();
        assert!(
            transfer(&second, None, &mut Default::default())
                .unwrap_err()
                .contains("確認後に変わった")
        );
        unchanged();
        assert_eq!(
            std::fs::read_to_string(root.join(r"dst\B\old-b.txt")).unwrap(),
            "someone else's"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    /// An item the copy engine fails on is noticed even when the operation as a whole is not
    /// aborted (here no dialog, so the test does not wait for anyone to press Skip).
    #[test]
    fn missed_items_are_noticed() {
        let root = tree("missed", &[r"src\locked.txt", r"src\free.txt"]);
        std::fs::create_dir(root.join("dst")).unwrap();
        let _ole = Apartment::new().unwrap();
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::File::options()
                .read(true)
                .share_mode(0)
                .open(root.join(r"src\locked.txt"))
                .unwrap()
        };
        let missed = Arc::new(AtomicBool::new(false));
        let sink: IFileOperationProgressSink = OperationProgress {
            missed: missed.clone(),
            ..Default::default()
        }
        .into();
        let op = operation(FILEOPERATION_FLAGS(
            FOF_NOCONFIRMATION.0 | FOF_NOERRORUI.0 | FOF_SILENT.0,
        ))
        .unwrap();
        // SAFETY: The fixture holds the operation, sink and item references on the test STA through execution.
        unsafe {
            op.Advise(&sink).unwrap();
            op.CopyItem(
                &item(&root.join("src")).unwrap(),
                &item(&root.join("dst")).unwrap(),
                PCWSTR::null(),
                None,
            )
            .unwrap();
            let _ = op.PerformOperations();
        }
        drop(held);
        assert!(missed.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn paste_destinations_keep_only_completed_shell_items() {
        let root = tree(
            "paste-destinations",
            &[r"src\free.txt", r"src\locked.txt", r"dst\existing.txt"],
        );
        let _ole = Apartment::new().unwrap();
        let dir = root.join("dst");
        let destinations = PasteDestinations::new(&dir);
        let missing = Arc::new(AtomicBool::new(false));
        let sink: IFileOperationProgressSink = OperationProgress {
            missed: missing.clone(),
            destinations: Some(destinations.clone()),
            ..Default::default()
        }
        .into();
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::File::options()
                .read(true)
                .share_mode(0)
                .open(root.join(r"src\locked.txt"))
                .unwrap()
        };
        let op = operation(FILEOPERATION_FLAGS(
            FOF_NOCONFIRMATION.0 | FOF_NOERRORUI.0 | FOF_SILENT.0,
        ))
        .unwrap();
        let target = item(&dir).unwrap();
        // SAFETY: The fixture holds the operation, sink and item references on the test STA through execution.
        unsafe {
            op.Advise(&sink).unwrap();
            for name in [r"src\free.txt", r"src\locked.txt"] {
                op.CopyItem(
                    &item(&root.join(name)).unwrap(),
                    &target,
                    PCWSTR::null(),
                    None,
                )
                .unwrap();
            }
            std::fs::write(dir.join("external.txt"), "created outside the transfer").unwrap();
            let _ = op.PerformOperations();
        }
        drop(held);
        assert!(missing.load(Ordering::Relaxed));
        assert_eq!(destinations.take(), HashSet::from(["free.txt".into()]));

        let existing = item(&dir.join("existing.txt")).unwrap();
        // SAFETY: The synchronous test callbacks receive live item references on this STA.
        unsafe {
            for status in [E_ABORT, COPYENGINE_S_USER_IGNORED] {
                sink.PostCopyItem(0, None, &target, PCWSTR::null(), status, &existing)
                    .unwrap();
            }
            sink.PostCopyItem(0, None, &target, PCWSTR::null(), S_OK, None)
                .unwrap();
        }
        assert!(destinations.take().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn duplicate_reports_the_name_chosen_by_the_shell() {
        let root = tree("duplicate-destination", &["original.txt"]);
        let _ole = Apartment::new().unwrap();
        let destinations = PasteDestinations::new(&root);
        assert_eq!(
            duplicate(
                &[root.join("original.txt")],
                &root,
                &destinations,
                &mut Default::default()
            )
            .unwrap(),
            (false, false)
        );
        let copied: HashSet<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "original.txt")
            .collect();
        assert_eq!(copied.len(), 1);
        assert_eq!(destinations.take(), copied);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn replacement_cleans_up_an_old_folder_whose_aside_name_is_too_long_for_shell() {
        let root = tree("long-aside", &[r"src\Folder\new.txt"]);
        let old = root.join(r"dst\Folder");
        let path_length = shell_path(&old).as_os_str().encode_wide().count();
        let name = "x".repeat(SHELL_MAX - path_length - 1);
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join(&name), b"old").unwrap();
        assert!(!exceeds_shell(&old, &old, 0, 0).unwrap());
        assert!(exceeds_shell(&old, &old.with_file_name("Folder~enyfile-old"), 0, 0).unwrap());
        let _ole = Apartment::new().unwrap();
        let plan = replace_plan(&root);
        let done = transfer(&plan, None, &mut Default::default()).unwrap();
        assert!(
            !done.aborted && !done.missed && done.kept.is_empty(),
            "{:?}",
            done.kept
        );
        assert!(old.join("new.txt").is_file());
        assert!(!old.with_file_name("Folder~enyfile-old").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Past MAX_PATH the copy engine fails partway: a move within the volume is one rename
    /// here, anything else is refused before a single item moves.
    #[test]
    fn beyond_max_path() {
        let deep = ["long-path-segment-1234567890"; 10].join("\\");
        let root = tree(
            "long",
            &[
                &format!(r"src\Deep\{deep}\日本語_😀.txt"),
                r"src\Deep\top.txt",
                r"src\short.txt",
            ],
        );
        std::fs::create_dir(root.join("dst")).unwrap();
        let _ole = Apartment::new().unwrap();
        let plan = |moved: bool| {
            let mut ask = |_: crate::paste::Question| unreachable!();
            crate::paste::plan(
                &[root.join(r"src\Deep"), root.join(r"src\short.txt")],
                &root.join("dst"),
                moved,
                &mut ask,
            )
            .unwrap()
            .unwrap()
        };
        let copy = plan(false);
        assert!(
            beyond_shell(&copy, &[None, None])
                .unwrap_err()
                .contains("中止")
        );
        assert!(transfer(&copy, None, &mut Default::default()).is_err());
        assert!(names(&root.join("dst")).is_empty());
        let source = root.join("src");
        assert!(
            duplicate(
                &[source.join("short.txt"), source.join("Deep")],
                &source,
                &PasteDestinations::new(&source),
                &mut Default::default(),
            )
            .unwrap_err()
            .contains("複製を中止")
        );
        assert_eq!(names(&source), ["Deep", "short.txt"]);
        let moved = plan(true);
        assert_eq!(beyond_shell(&moved, &[None, None]).unwrap(), [true, false]);
        // The Shell moves the short item first. A denied direct move must still report that change.
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::File::options()
                .read(true)
                .share_mode(0)
                .open(source.join(r"Deep\top.txt"))
                .unwrap()
        };
        let mut changes = crate::ChangedFolders::default();
        assert!(transfer(&moved, None, &mut changes).is_err());
        assert!(root.join(r"dst\short.txt").is_file());
        assert!(!source.join("short.txt").exists());
        assert!(changes.affects(&source));
        assert!(changes.invalidates(&source.join(format!(r"Deep\{deep}"))));
        assert!(changes.affects(&root.join("dst")));
        assert!(!changes.affects(&root));
        drop(held);
        std::fs::rename(root.join(r"dst\short.txt"), source.join("short.txt")).unwrap();

        let done = transfer(&plan(true), None, &mut Default::default()).unwrap();
        assert!(!done.aborted && !done.missed);
        assert_eq!(names(&root.join("src")), Vec::<String>::new());
        assert_eq!(names(&root.join("dst")), ["Deep", "short.txt"]);
        let file = root.join(format!(r"dst\Deep\{deep}\日本語_😀.txt"));
        assert!(file.as_os_str().len() > SHELL_MAX && std::fs::read_to_string(&file).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn verbatim_forms() {
        assert_eq!(verbatim(Path::new(r"C:\a\b")), Path::new(r"\\?\C:\a\b"));
        assert_eq!(
            verbatim(Path::new(r"\\server\share\a")),
            Path::new(r"\\?\UNC\server\share\a")
        );
        assert_eq!(verbatim(Path::new(r"\\?\C:\a.")), Path::new(r"\\?\C:\a."));
    }
    #[test]
    fn set_aside_and_restore() {
        let root = tree(
            "aside",
            &[r"A\a.txt", r"A~enyfile-old\taken.txt", r"B\b.txt"],
        );
        let (a, b) = (root.join("A"), root.join("B"));
        let before = snapshot(&root);
        // A taken temporary name moves on to the next one.
        let aside = set_aside(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(aside[0].1, root.join("A~enyfile-old-2"));
        // Once the new item holds the name, the old one stays aside: neither is lost.
        std::fs::create_dir(&b).unwrap();
        std::fs::write(b.join("b.txt"), b"new destination data").unwrap();
        let kept = PathBuf::from("B~enyfile-old");
        assert_eq!(restore(&aside), [root.join(&kept)]);
        let mut expected = before;
        expected.insert(kept.clone(), None);
        let old_data = expected
            .insert(
                PathBuf::from(r"B\b.txt"),
                Some(b"new destination data".to_vec()),
            )
            .unwrap();
        expected.insert(kept.join("b.txt"), old_data);
        assert_eq!(snapshot(&root), expected);
        // A failure partway puts the earlier ones back.
        let error = set_aside(&[a.clone(), root.join("missing")]).unwrap_err();
        assert!(error.contains("missing"), "{error}");
        assert_eq!(snapshot(&root), expected);
        // A file held open inside for a moment (a scanner) is waited out; held for good, the
        // set-aside fails and nothing is renamed.
        let hold = || {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::File::options()
                .read(true)
                .share_mode(0)
                .open(a.join("a.txt"))
                .unwrap()
        };
        let held = hold();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        let aside = set_aside(std::slice::from_ref(&a)).unwrap();
        release.join().unwrap();
        assert!(restore(&aside).is_empty());
        let held = hold();
        assert!(set_aside(std::slice::from_ref(&a)).is_err());
        drop(held);
        assert_eq!(names(&a), ["a.txt"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
