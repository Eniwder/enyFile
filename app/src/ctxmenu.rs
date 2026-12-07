//! The Explorer context menu (right click). It runs on its own STA thread with a hidden
//! window, so the menu's modal loop and Shell extensions never re-enter Slint's event loop.
//! The thread lives as long as the app: Shell verbs such as "Copy" may leave a clipboard
//! object on it, and dialogs they open keep running there.
use std::{cell::RefCell, path::PathBuf, sync::mpsc};
use windows::{
    Win32::{
        Foundation::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{Interface, PCSTR, PCWSTR, PSTR, w},
};

pub enum Target {
    /// Selected files and folders (all in one folder).
    Items(Vec<PathBuf>),
    /// The folder background: New, Paste, Properties, ...
    Background(PathBuf),
}
pub struct Request {
    pub pane: usize,
    pub target: Target,
    /// Main window, to give activation back after the menu.
    pub owner: isize,
    /// Shift held: extended verbs, as in Explorer.
    pub extended: bool,
    /// Run this verb (e.g. "properties" for Alt+Enter) without showing the menu.
    pub verb: Option<&'static str>,
}
impl Request {
    fn run(self, execute: impl FnOnce(Self) -> Outcome) -> Response {
        Response {
            pane: self.pane,
            outcome: execute(self),
        }
    }
}

pub struct Response {
    pub pane: usize,
    pub outcome: Outcome,
}

pub enum Outcome {
    /// Verbs the app handles itself, so its own conflict and rename dialogs are used:
    /// the folder to paste into, the item to rename.
    Paste(PathBuf),
    Rename(PathBuf),
    Done,
    Failed(String),
}

thread_local! {
    /// The menu being shown; owner-drawn submenus ("Send to", "Open with") need its messages.
    static CURRENT: RefCell<Option<IContextMenu>> = const { RefCell::new(None) };
}

pub struct Menus {
    tx: mpsc::Sender<Request>,
    hwnd: isize,
}
impl Menus {
    pub fn start(reply: impl Fn(Response) + Send + 'static) -> Option<Self> {
        let (tx, rx) = mpsc::channel::<Request>();
        let (ready_tx, ready_rx) = mpsc::channel();
        // SAFETY: The worker owns the window and dispatches initialized messages on its creating thread.
        std::thread::spawn(move || unsafe {
            let Ok(_ole) = crate::shell::Apartment::new() else {
                let _ = ready_tx.send(None);
                return;
            };
            let Ok(instance) = GetModuleHandleW(None) else {
                let _ = ready_tx.send(None);
                return;
            };
            let class = w!("enyFileMenuHost");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            );
            let Ok(hwnd) = hwnd else {
                let _ = ready_tx.send(None);
                return;
            };
            let _ = ready_tx.send(Some(hwnd.0 as isize));
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                if msg.message == WM_APP {
                    while let Ok(request) = rx.try_recv() {
                        reply(request.run(|request| show(hwnd, request)));
                    }
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });
        let hwnd = ready_rx.recv().ok().flatten()?;
        Some(Self { tx, hwnd })
    }
    pub fn show(&self, request: Request) {
        if self.tx.send(request).is_ok() {
            // SAFETY: The request lives in the channel; the posted message carries no pointer.
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(self.hwnd as *mut _)),
                    WM_APP,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if matches!(
        msg,
        WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR
    ) {
        let handled = CURRENT.with(|current| {
            let current = current.borrow();
            let menu = current.as_ref()?;
            if let Ok(menu) = menu.cast::<IContextMenu3>() {
                let mut result = LRESULT(0);
                // SAFETY: Windows supplies the message parameters for this synchronous dispatch; result is writable.
                unsafe { menu.HandleMenuMsg2(msg, wparam, lparam, Some(&mut result)) }
                    .ok()
                    .map(|_| result)
            } else if let Ok(menu) = menu.cast::<IContextMenu2>() {
                // SAFETY: The current menu lives on this STA and Windows message parameters are forwarded in the callback.
                unsafe { menu.HandleMenuMsg(msg, wparam, lparam) }
                    .ok()
                    .map(|_| LRESULT(0))
            } else {
                None
            }
        });
        if let Some(result) = handled {
            return result;
        }
    }
    // SAFETY: These arguments belong to the active window procedure invocation.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn wide(path: &std::path::Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    crate::shell::shell_path(path)
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect()
}
unsafe fn items_menu(paths: &[PathBuf]) -> windows::core::Result<IContextMenu> {
    let array =
        crate::shell::item_array(paths).map_err(|e| windows::core::Error::new(E_FAIL, e))?;
    // SAFETY: The Shell item array is created on this STA and stays alive through binding.
    unsafe { array.BindToHandler(None, &BHID_SFUIObject) }
}
unsafe fn background_menu(
    dir: &std::path::Path,
    hwnd: HWND,
) -> windows::core::Result<IContextMenu> {
    let dir = wide(dir);
    // SAFETY: The menu worker supplies its HWND and a live terminated path on its STA.
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(dir.as_ptr()), None)?;
        let folder: IShellFolder = item.BindToHandler(None, &BHID_SFObject)?;
        folder.CreateViewObject(hwnd)
    }
}
fn verb(menu: &IContextMenu, id: usize) -> String {
    let mut buffer = [0u16; 128];
    // SAFETY: The writable buffer capacity is passed in UTF-16 units as required by GCS_VERBW.
    let ok = unsafe {
        menu.GetCommandString(
            id,
            GCS_VERBW,
            None,
            PSTR(buffer.as_mut_ptr().cast()),
            buffer.len() as u32,
        )
    };
    if ok.is_err() {
        return String::new();
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(0);
    String::from_utf16_lossy(&buffer[..len]).to_lowercase()
}

fn show(hwnd: HWND, request: Request) -> Outcome {
    const FIRST: u32 = 1;
    // `wide` strips `\\?\`; refuse names that would then mean another file (or folder,
    // for New and Paste on the background).
    let checked = match &request.target {
        Target::Items(paths) => paths
            .iter()
            .try_for_each(|p| crate::shell::os_path(p).map(drop)),
        Target::Background(dir) => crate::shell::os_path(dir).map(drop),
    };
    if let Err(e) = checked {
        return Outcome::Failed(e);
    }
    // SAFETY: The menu worker owns the owner window and menu; invocation-info pointers refer to live local strings.
    unsafe {
        // Verbs that start a program (Open, Run as administrator) start it in the items'
        // folder, as Explorer does, not in enyFile's working folder.
        let folder = match &request.target {
            Target::Items(paths) => paths.first().and_then(|p| p.parent()).map(wide),
            Target::Background(dir) => Some(wide(dir)),
        };
        let folder = folder
            .as_ref()
            .map_or(PCWSTR::null(), |f| PCWSTR(f.as_ptr()));
        let menu = match &request.target {
            Target::Items(paths) => items_menu(paths),
            Target::Background(dir) => background_menu(dir, hwnd),
        };
        let menu = match menu {
            Ok(menu) => menu,
            Err(e) => return Outcome::Failed(e.to_string()),
        };
        let Ok(popup) = CreatePopupMenu() else {
            return Outcome::Failed("CreatePopupMenu".into());
        };
        let mut flags = CMF_NORMAL | CMF_CANRENAME;
        if request.extended {
            flags |= CMF_EXTENDEDVERBS;
        }
        if menu
            .QueryContextMenu(popup, 0, FIRST, 0x7FFF, flags)
            .is_err()
        {
            let _ = DestroyMenu(popup);
            return Outcome::Failed("QueryContextMenu".into());
        }
        // Run on this thread, which outlives the call: dialogs such as Properties stay open.
        if let Some(verb) = request.verb {
            let ansi: Vec<u8> = verb.bytes().chain(Some(0)).collect();
            let wide: Vec<u16> = verb.encode_utf16().chain(Some(0)).collect();
            let info = CMINVOKECOMMANDINFOEX {
                cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                fMask: 0x4000, /* CMIC_MASK_UNICODE */
                hwnd: HWND(request.owner as *mut _),
                lpVerb: PCSTR(ansi.as_ptr()),
                lpVerbW: PCWSTR(wide.as_ptr()),
                lpDirectoryW: folder,
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            let result = menu.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO);
            let _ = DestroyMenu(popup);
            return match result {
                Ok(()) => Outcome::Done,
                Err(e) => Outcome::Failed(e.to_string()),
            };
        }
        CURRENT.with(|c| *c.borrow_mut() = Some(menu.clone()));
        let mut point = POINT::default();
        let _ = GetCursorPos(&mut point);
        // A menu only closes on outside clicks when its owner is the foreground window.
        let _ = SetForegroundWindow(hwnd);
        let command = TrackPopupMenuEx(
            popup,
            (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
            point.x,
            point.y,
            hwnd,
            None,
        )
        .0 as u32;
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let outcome = if command < FIRST {
            Outcome::Done
        } else {
            let id = (command - FIRST) as usize;
            let selected_verb = verb(&menu, id);
            if selected_verb == "delete" {
                let targets = match &request.target {
                    Target::Items(paths) => format!("{paths:?}"),
                    Target::Background(path) => format!("{path:?}"),
                };
                crate::recovery::record(format!(
                    "delete: context menu invoked; targets={targets}; handled by Shell context menu (no per-item callbacks)"
                ));
            }
            match own_verb(&selected_verb, &request.target) {
                Some(outcome) => outcome,
                None => {
                    let info = CMINVOKECOMMANDINFOEX {
                        cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                        fMask: 0x4000 /* CMIC_MASK_UNICODE */ | CMIC_MASK_PTINVOKE,
                        hwnd,
                        lpVerb: PCSTR(id as *const u8),
                        lpVerbW: PCWSTR(id as *const u16),
                        lpDirectoryW: folder,
                        nShow: SW_SHOWNORMAL.0,
                        ptInvoke: point,
                        ..Default::default()
                    };
                    let result =
                        menu.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO);
                    if selected_verb == "delete" {
                        crate::recovery::checkpoint(format!(
                            "delete: context menu returned; result={result:?}"
                        ));
                    }
                    match result {
                        Ok(()) => Outcome::Done,
                        Err(e) => Outcome::Failed(e.to_string()),
                    }
                }
            }
        };
        CURRENT.with(|c| *c.borrow_mut() = None);
        let _ = DestroyMenu(popup);
        let _ = SetForegroundWindow(HWND(request.owner as *mut _));
        outcome
    }
}

/// Verbs the app runs itself, on the menu's own target (not on what the pane shows by the
/// time the menu returns). None: let the Shell run the verb.
fn own_verb(verb: &str, target: &Target) -> Option<Outcome> {
    let single = match target {
        Target::Items(paths) if paths.len() == 1 => Some(&paths[0]),
        _ => None,
    };
    Some(match (verb, target) {
        ("paste", Target::Background(dir)) => Outcome::Paste(dir.clone()),
        ("paste", _) => single.map_or(Outcome::Done, |folder| Outcome::Paste(folder.clone())),
        // A drive's label is not a name our dialog can change.
        ("rename", _) => single
            .filter(|p| p.parent().is_some())
            .map_or(Outcome::Done, |p| Outcome::Rename(p.clone())),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    /// Audit #5: Paste goes into the folder right-clicked, Rename renames the item right-clicked.
    #[test]
    fn queued_menu_responses_keep_each_requests_pane_and_target() {
        let request = |pane, target| Request {
            pane,
            target,
            owner: 0,
            extended: false,
            verb: None,
        };
        let file = PathBuf::from(r"C:\left\file.txt");
        let dir = PathBuf::from(r"C:\right");
        let requests = [
            request(0, Target::Items(vec![file.clone()])),
            request(1, Target::Background(dir.clone())),
        ];
        let [first, second] = requests;
        let first = first.run(|r| own_verb("rename", &r.target).unwrap());
        let second = second.run(|r| own_verb("paste", &r.target).unwrap());
        assert!(matches!(first, Response { pane: 0, outcome: Outcome::Rename(p) } if p == file));
        assert!(matches!(second, Response { pane: 1, outcome: Outcome::Paste(p) } if p == dir));
    }

    #[test]
    fn own_verbs_use_the_menu_target() {
        let one = |p: &str| Target::Items(vec![PathBuf::from(p)]);
        let two = Target::Items(vec![PathBuf::from(r"C:\a"), PathBuf::from(r"C:\b")]);
        let is = |o: Option<Outcome>, path: &str| matches!(o, Some(Outcome::Paste(p) | Outcome::Rename(p)) if p == Path::new(path));
        let done = |o: Option<Outcome>| matches!(o, Some(Outcome::Done));
        assert!(is(own_verb("paste", &one(r"C:\dir\sub")), r"C:\dir\sub"));
        assert!(
            matches!(own_verb("paste", &Target::Background(PathBuf::from(r"C:\dir"))), Some(Outcome::Paste(p)) if p == Path::new(r"C:\dir"))
        );
        assert!(done(own_verb("paste", &two)));
        assert!(
            matches!(own_verb("rename", &one(r"C:\dir\a.txt")), Some(Outcome::Rename(p)) if p == Path::new(r"C:\dir\a.txt"))
        );
        assert!(done(own_verb("rename", &one(r"\\?\D:\"))));
        assert!(done(own_verb("rename", &one(r"D:\"))));
        assert!(done(own_verb("rename", &two)));
        assert!(own_verb("delete", &one(r"C:\dir\a.txt")).is_none());
    }
}
