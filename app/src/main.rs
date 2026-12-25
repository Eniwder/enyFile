#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod agent;
mod agent_panel;
mod callbacks;
mod clipmark;
mod compare;
mod compare_view;
mod config;
mod ctxmenu;
mod demo;
mod dnd;
mod duplicates;
mod finder;
mod icons;
mod listing;
mod network_smoke;
mod pane_listing;
mod paste;
mod pathid;
mod pathinput;
mod props;
mod recovery;
mod rendercheck;
mod rows;
mod search_view;
mod settings;
mod shell;
mod smoke;
mod theme;
use agent_panel::Agent;
use compare_view::Comparing;
use listing::{Drive, Selection};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use rows::{RowsModel, Slot, Snapshot, Special};
use search_view::{Finding, Found, Session};
use slint::{ComponentHandle, Model, ModelNotify, ModelRc};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Condvar, Mutex, atomic::AtomicBool, mpsc},
    time::{Duration, Instant},
};
use windows::Win32::Foundation::HWND;
slint::slint! { export { App, DropHit, Row, AskInfo, PaneInfo, BookmarkRow, PlaceRow, ColorRow, ExtRow, Theme, Columns, AgentLine, PropRow, DriveButton, PickerColor } from "src/ui.slint"; }

#[derive(Clone)]
struct Saved {
    path: PathBuf,
    selection: Selection,
    current: Option<Arc<PathBuf>>,
    anchor: Option<Arc<PathBuf>>,
}
#[derive(Clone)]
enum Mode {
    New(Option<Arc<PathBuf>>),
    Back,
    Forward,
    Refresh,
    CompareRefresh,
    /// Background refresh: never start a stopped WSL distribution.
    Automatic,
    /// Refresh and move the cursor to exactly the created or renamed item.
    Made(Arc<PathBuf>),
    Sort,
    /// Refresh after paste and select destinations confirmed by the Shell.
    Pasted(Arc<HashSet<OsString>>),
    /// Back from search results to the folder as it was.
    Return(Saved, Option<Special>),
}

impl Mode {
    fn opens_folder(&self) -> bool {
        matches!(
            self,
            Self::New(_) | Self::Back | Self::Forward | Self::Return(..)
        )
    }
}

type Filter = (String, listing::Pattern);

#[derive(Clone)]
enum FilterChange {
    /// Apply after the current disk read supplies an in-memory listing.
    Queued(Option<Filter>),
    /// The current job is building the listing for this condition.
    Applying(Option<Filter>),
}

impl FilterChange {
    fn desired(&self) -> &Option<Filter> {
        match self {
            Self::Queued(desired) | Self::Applying(desired) => desired,
        }
    }
}

struct Job {
    progress: Arc<Mutex<Instant>>,
    generation: u64,
    path: PathBuf,
    source: Option<Arc<Snapshot>>,
    column: usize,
    descending: bool,
    show_hidden: bool,
    filter: Option<listing::Pattern>,
    automatic: bool,
}
/// Rename / new file / new folder, waiting for a name in the name dialog.
enum NameKind {
    Rename(PathBuf),
    NewFile,
    NewFolder,
}
struct Naming {
    pane: usize,
    dir: PathBuf,
    kind: NameKind,
    search_root: Option<PathBuf>,
    /// Lower-cased names already in the folder (the renamed item itself excluded).
    taken: HashSet<String>,
}
struct FileCompletion {
    changes: ChangedFolders,
    search_root: Option<PathBuf>,
    outcome: FileOutcome,
}

enum FileOutcome {
    Paste(
        usize,
        PathBuf,
        HashSet<OsString>,
        Result<PasteOutcome, String>,
    ),
    Delete {
        result: Result<bool, String>,
        answered: bool,
    },
    Name(usize, PathBuf, Result<Arc<PathBuf>, String>),
}

enum FileSelection {
    Preserve,
    Paste(usize, PathBuf, Arc<HashSet<OsString>>),
    Name(usize, PathBuf, Arc<PathBuf>),
}

enum Reply {
    /// Per-file icons (exe, lnk, ...) of the listing in this pane are ready.
    Icons(usize, u64),
    Drives(Arc<Vec<Drive>>),
    Duplicates(usize, Arc<AtomicBool>, duplicates::ResultRows),
    Menu(ctxmenu::Response),
    FileDone(FileCompletion),
    Listing(usize, u64, Result<Arc<Snapshot>, String>),
    AutomaticSkipped(usize, u64, String),
    Changed(usize, PathBuf),
    ClipboardFiles(u32, Arc<clipmark::Files>),
    Resumed,
    RecoverRendering(&'static str),
    Ask(usize, paste::Question, AnswerTx),
    /// A delete's confirmation was answered yes (or there was none).
    Deleting,
    Opened(Result<(), String>),
    /// A `shell:` name typed in pane `usize`: its folder, or None when Explorer showed it.
    ShellFolder(usize, u64, Result<Option<PathBuf>, String>),
    Picked(settings::FolderPick, PathBuf),
    /// From the recursive search walk `u64` of a pane.
    Finder(usize, u64, finder::Event),
    /// From agent run `u64` (Ctrl+I).
    Agent(u64, agent::Event),
    /// The settings dialog's hint for an empty agent program field.
    AgentFound(String),
    AgentVersion(u64, Result<String, String>),
    /// The memory file at startup, accepted as it is when no accepted text is known yet.
    MemoryBaseline(Result<String, String>),
    /// 元に戻す wrote the accepted memory back.
    MemoryRestored(std::io::Result<agent::MemoryRestore>),
    /// The properties dialog `u64` (Alt+Enter): the item read, then its SHA-256.
    Props(u64, Result<props::Info, String>),
    Hash(u64, props::Hashing),
    Usage(u64, props::Measuring),
}
thread_local! {
    static CONTROLLER: RefCell<Option<Rc<RefCell<Controller>>>> = const { RefCell::new(None) };
    static SESSION_ENDING: Cell<bool> = const { Cell::new(false) };
}
/// Hands a worker result to the UI thread; the event loop wakes only when something arrives.
fn post(reply: Reply) -> bool {
    slint::invoke_from_event_loop(move || {
        if SESSION_ENDING.get() {
            return;
        }
        if let Some(c) = CONTROLLER.with(|c| c.borrow().clone()) {
            c.borrow_mut().handle(reply);
        }
    })
    .is_ok()
}

/// Called synchronously from WM_ENDSESSION, not queued: Windows can kill the
/// process after we return. Do not open dialogs or wait for worker threads.
fn end_session() {
    if SESSION_ENDING.replace(true) {
        return;
    }
    let status = if let Some(c) = CONTROLLER.with(|c| c.borrow().clone()) {
        if let Ok(mut c) = c.try_borrow_mut() {
            c.remember_window();
            let saved = c.config.save();
            c.typing.stop();
            c.agent.clock.stop();
            if let Some(run) = &c.agent.run {
                run.cancel();
            }
            c.stop_props();
            for pane in &mut c.panes {
                pane.busy.stop();
                pane.deadline.stop();
                pane.watch = None;
                pane.finder = None;
                pane.worker.cancel();
            }
            format!(
                "Windows session ending: settings={}; operations={}; confirming={}; background stop requested",
                saved.map_or_else(|e| format!("save failed ({e})"), |()| "saved".into()),
                c.operations,
                c.confirming
            )
        } else {
            "Windows session ending: controller busy; settings save skipped".into()
        }
    } else {
        "Windows session ending: controller already released".into()
    };
    recovery::checkpoint(status);
    let _ = slint::quit_event_loop();
}

type IconRequest = icons::Key;

struct Mail {
    generation: u64,
    icons: Vec<IconRequest>,
    pending: Option<Job>,
    closed: bool,
    working: bool,
}
impl Mail {
    fn can_load_icons(&self, generation: u64) -> bool {
        self.generation == generation
            && !self.closed
            && self.pending.is_none()
            && self.icons.is_empty()
    }
}
/// One listing/sort worker per pane. A newer request replaces an unstarted older one.
struct Worker {
    mail: Arc<(Mutex<Mail>, Condvar)>,
    thread: std::thread::JoinHandle<()>,
}
impl Worker {
    fn new(pane: usize) -> Self {
        Self::with_replies(pane, post)
    }
    fn with_replies(pane: usize, post: impl Fn(Reply) -> bool + Send + 'static) -> Self {
        Self::with_icon_loader(pane, post, icons::ensure_entry)
    }
    fn with_icon_loader(
        pane: usize,
        post: impl Fn(Reply) -> bool + Send + 'static,
        load_icon: impl Fn(&IconRequest) -> bool + Send + 'static,
    ) -> Self {
        let mail = Arc::new((
            Mutex::new(Mail {
                generation: 0,
                icons: Vec::new(),
                pending: None,
                closed: false,
                working: true,
            }),
            Condvar::new(),
        ));
        let worker = mail.clone();
        let thread = std::thread::spawn(move || {
            // File type names come from the Shell, which needs COM on this thread.
            let _com = shell::Apartment::new();
            let (lock, cv) = &*worker;
            let load_icons = |generation, requests: Vec<IconRequest>| {
                let mut loaded = false;
                for key in requests {
                    if !lock.lock().unwrap().can_load_icons(generation) {
                        break;
                    }
                    loaded |= load_icon(&key);
                }
                !loaded || post(Reply::Icons(pane, generation))
            };
            loop {
                let job = {
                    let mut m = lock.lock().unwrap();
                    m.working = false;
                    while m.pending.is_none() && m.icons.is_empty() && !m.closed {
                        m = cv.wait(m).unwrap();
                    }
                    if m.closed {
                        return;
                    }
                    m.working = true;
                    if m.pending.is_none() {
                        let generation = m.generation;
                        let requests = std::mem::take(&mut m.icons);
                        drop(m);
                        if !load_icons(generation, requests) {
                            return;
                        }
                        continue;
                    }
                    m.pending.take().unwrap()
                };
                if job.automatic {
                    let reason = match shell::wsl_running(&job.path) {
                        Ok(true) => None,
                        Ok(false) => Some("WSLは停止中です。F5で再接続できます".to_string()),
                        Err(e) => Some(format!("自動更新を見送りました: {e}。F5で再試行できます")),
                    };
                    if let Some(reason) = reason {
                        if !post(Reply::AutomaticSkipped(pane, job.generation, reason)) {
                            return;
                        }
                        continue;
                    }
                }
                let mut last_progress = Instant::now();
                *job.progress.lock().unwrap() = last_progress;
                let mut progress = || {
                    let now = Instant::now();
                    if now.duration_since(last_progress) >= Duration::from_millis(250) {
                        *job.progress.lock().unwrap() = now;
                        last_progress = now;
                    }
                };
                let result = if let Some(source) = job.source {
                    let rows = source
                        .unfiltered
                        .as_ref()
                        .map_or_else(|| source.rows.clone(), |all| all.as_ref().clone());
                    Ok((
                        source.dir.clone(),
                        rows,
                        source.volume.clone(),
                        source.incomplete,
                    ))
                } else {
                    listing::read(&job.path, job.show_hidden, &mut progress).map(
                        |(dir, rows, incomplete)| {
                            let volume = listing::volume(&dir).map(Arc::new);
                            (dir, rows, volume, incomplete)
                        },
                    )
                };
                let result = result.map(|(dir, mut rows, volume, incomplete)| {
                    listing::sort(&mut rows, job.column, job.descending);
                    let mut snapshot =
                        Snapshot::with_filter(dir, rows, volume, job.filter.as_ref());
                    snapshot.incomplete = incomplete;
                    Arc::new(snapshot)
                });
                // Kind icons the Shell failed to give (it can be busy): asked again below.
                let mut missing: Vec<(icons::Key, bool)> = match &result {
                    Ok(snapshot) => snapshot
                        .unfiltered
                        .as_deref()
                        .unwrap_or(&snapshot.rows)
                        .iter()
                        .filter(|e| icons::get(&e.type_icon).is_none())
                        .map(|e| (e.type_icon.clone(), e.directory))
                        .collect(),
                    _ => Vec::new(),
                };
                missing.sort();
                missing.dedup();
                if !post(Reply::Listing(pane, job.generation, result)) {
                    return;
                }
                'retry_types: for _ in 0..3 {
                    if missing.is_empty() {
                        break;
                    }
                    // Fill visible file icons during the retry delay. Navigation still wins.
                    let deadline = Instant::now() + icons::RETRY;
                    loop {
                        let waiting = lock.lock().unwrap();
                        let mut waiting = cv
                            .wait_timeout_while(
                                waiting,
                                deadline.saturating_duration_since(Instant::now()),
                                |m| m.can_load_icons(job.generation),
                            )
                            .unwrap()
                            .0;
                        if waiting.pending.is_some()
                            || waiting.closed
                            || waiting.generation != job.generation
                        {
                            break 'retry_types;
                        }
                        let requests = std::mem::take(&mut waiting.icons);
                        drop(waiting);
                        if !load_icons(job.generation, requests) {
                            return;
                        }
                        if Instant::now() >= deadline {
                            break;
                        }
                    }
                    for (key, directory) in &missing {
                        icons::ensure_type(key, *directory);
                    }
                    let before = missing.len();
                    missing.retain(|(key, _)| icons::get(key).is_none());
                    if missing.len() < before && !post(Reply::Icons(pane, job.generation)) {
                        return;
                    }
                }
            }
        });
        Self { mail, thread }
    }
    /// Best effort: some remote filesystem drivers cannot cancel a blocked request.
    /// Never join this thread from the UI, even when cancellation is unsupported.
    fn cancel(&self) {
        use std::os::windows::io::AsRawHandle;
        let mut mail = self.mail.0.lock().unwrap();
        mail.pending = None;
        mail.icons.clear();
        drop(mail);
        let handle = windows::Win32::Foundation::HANDLE(self.thread.as_raw_handle());
        // SAFETY: The join handle keeps the thread handle open through cancellation.
        let _ = unsafe { windows::Win32::System::IO::CancelSynchronousIo(handle) };
    }
    /// Keep at most one retiring worker per pane. A finished worker frees its slot.
    fn recover(&mut self, retiring: &mut Option<Self>, replacement: impl FnOnce() -> Self) -> bool {
        self.cancel();
        if !self.mail.0.lock().unwrap().working && !self.thread.is_finished() {
            return true;
        }
        if retiring
            .as_ref()
            .is_some_and(|worker| worker.thread.is_finished())
        {
            *retiring = None;
        }
        if retiring.is_some() {
            return false;
        }
        let old = std::mem::replace(self, replacement());
        old.close();
        *retiring = Some(old);
        true
    }
    fn close(&self) {
        let (lock, cv) = &*self.mail;
        lock.lock().unwrap().closed = true;
        cv.notify_one();
    }
    fn request_icons(&self, generation: u64, icons: Vec<IconRequest>) {
        let (lock, cv) = &*self.mail;
        let mut mail = lock.lock().unwrap();
        // A replacement worker may start at generation zero after a listing timeout.
        if generation < mail.generation {
            return;
        }
        mail.generation = generation;
        mail.icons = icons;
        cv.notify_one();
    }
    fn submit(&self, job: Job) {
        let (lock, cv) = &*self.mail;
        let mut mail = lock.lock().unwrap();
        mail.generation = job.generation;
        mail.pending = Some(job);
        mail.icons.clear();
        cv.notify_one();
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.close();
    }
}
type PaintState = (usize, Option<usize>, Option<Special>, usize);

struct Pane {
    model: Rc<RowsModel>,
    worker: Worker,
    retiring_worker: Option<Worker>,
    generation: u64,
    /// Navigation intent only; refreshes and sorts must not invalidate a Shell lookup.
    navigation: u64,
    pending: Option<Mode>,
    pending_path: PathBuf,
    /// The worker's order can differ after a comparison ends during a read.
    pending_order: (usize, bool),
    listing_progress: Arc<Mutex<Instant>>,
    /// The in-flight listing may predate a change to its folder.
    stale: bool,
    watch: Option<shell::Watch>,
    busy: slint::Timer,
    deadline: slint::Timer,
    wsl_paused: bool,
    back: Vec<Saved>,
    forward: Vec<Saved>,
    column: usize,
    descending: bool,
    prefix: String,
    /// Shift+letter opened a remembered folder: the drive root to open if it is gone.
    fallback: Option<PathBuf>,
    typed: Instant,
    /// Ctrl+Shift+F: the text and its pattern. Cleared when another folder opens.
    filter: Option<Filter>,
    pending_filter: Option<FilterChange>,
    /// Ctrl+Alt+Shift+F: the walk of the tree, kept while the search bar or results are open.
    finder: Option<Session>,
    search_workers: search_view::SearchWorkers,
    /// Ctrl+Alt+Shift+F: the list shows search results instead of the folder.
    found: Option<Found>,
    /// Where the cursor was at the last paint (listing, cursor, ".." / drive / gap, page).
    painted: Cell<Option<PaintState>>,
}
impl Pane {
    fn invalidate_listing(&mut self) {
        self.generation += 1;
        self.pending_filter = None;
        self.worker.request_icons(self.generation, Vec::new());
    }
}
/// "読み込み中…" waits this long: quick reloads (watch, after a delete) would only flicker.
const BUSY_DELAY: Duration = Duration::from_millis(300);
const LISTING_TIMEOUT: Duration = Duration::from_secs(20);
struct Controller {
    clipboard_reader: mpsc::SyncSender<()>,
    clipboard_sequence: Option<u32>,
    ui: slint::Weak<App>,
    /// Always four; the layout (2, 3 or 4 panes) decides how many are shown.
    panes: [Pane; 4],
    active: usize,
    operations: usize,
    /// Deletes whose Windows confirmation is not answered yet: pane keys wait.
    confirming: usize,
    render_rebuild: recovery::RebuildSchedule,
    /// Conflict questions from paste workers; the front one is on screen.
    asking: VecDeque<(usize, paste::Question, AnswerTx)>,
    config: config::Config,
    /// Places being edited in the settings dialog.
    /// 0..4 toolbar places, 4..6 start folders (left, right).
    settings: [pathinput::Draft; 7],
    /// Colors and font being edited in the settings dialog.
    settings_colors: Vec<slint::Color>,
    settings_ext: Vec<(String, slint::Color)>,
    settings_font: (String, f32),
    settings_agent_folders: Vec<PathBuf>,
    /// The bookmark editor's copy as typed (name, path), saved by its 保存.
    bookmark_draft: Vec<settings::BookmarkDraft>,
    next_bookmark_row: usize,
    bookmark_picks: settings::FolderPicks,
    settings_picks: settings::FolderPicks,
    agent: Agent,
    drives: Arc<Vec<Drive>>,
    menus: Option<ctxmenu::Menus>,
    finding: Option<Finding>,
    /// Last Ctrl+F text, for Ctrl+G and the next Ctrl+F.
    search: String,
    /// Last recursive search text and the id of the latest search.
    tree_search: String,
    searches: u64,
    typing: slint::Timer,
    /// `finder::INDEX_LIMIT`; the smoke test lowers it.
    index_limit: usize,
    /// The smoke test: what a drag would carry, instead of starting the system drag loop
    /// (which would drop on whatever window is under the idle mouse).
    drag_probe: Option<Vec<PathBuf>>,
    /// The cursor in the folder last shown on each drive (`config.drive_dirs`).
    drive_cursors: HashMap<String, Option<Arc<PathBuf>>>,
    naming: Option<Naming>,
    compare: Option<Comparing>,
    compare_workers: compare_view::FolderWorkers,
    duplicate_workers: duplicates::Workers,
    /// The pane active before the current one: what Ctrl+Shift+D compares with.
    previous: usize,
    /// `--demo`: drives and volume names (this machine's) are not shown.
    demo: bool,
    /// Alt+Enter: the properties dialog, and how many have been opened (its id).
    props: Option<props::Props>,
    props_opened: u64,
    props_workers: props::PropsWorkers,
}
/// "D:" for a path on drive D (with or without `\\?\`); None for network shares.
fn drive_of(path: &Path) -> Option<String> {
    let plain = shell::shell_path(path);
    let mut chars = plain.to_str()?.chars();
    match (chars.next(), chars.next()) {
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic() => {
            Some(format!("{}:", letter.to_ascii_uppercase()))
        }
        _ => None,
    }
}
fn display(path: &Path) -> String {
    shell::shell_path(path).to_string_lossy().into_owned()
}
/// [`display`] for reading only (messages, dialogs): hidden characters as visible marks.
/// Text that may be edited or copied keeps the real path.
fn shown(path: &Path) -> String {
    listing::visible(&display(path)).into_owned()
}
fn is_key_text(text: &str) -> bool {
    // Match Slint's TextInput: non-text keys use control codes or U+F700–U+F7FF.
    !text.is_empty()
        && text
            .chars()
            .all(|ch| !ch.is_control() && !('\u{f700}'..='\u{f7ff}').contains(&ch))
}
fn hwnd(ui: &App) -> Option<HWND> {
    let handle = ui.window().window_handle();
    match handle.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
        _ => None,
    }
}
impl Controller {
    fn set_clipboard_marks(&self, files: Arc<clipmark::Files>) {
        for pane in &self.panes {
            if files.is_empty() && pane.model.clipboard.borrow().is_empty() {
                continue;
            }
            *pane.model.clipboard.borrow_mut() = files.clone();
            for row in 0..pane.model.row_count() {
                pane.model.notify.row_changed(row);
            }
        }
    }
    fn sync_clipboard_marks(&mut self) {
        if self.clipboard_sequence != Some(shell::clipboard_sequence()) {
            // Keep the last successful decoration while a new owner is busy.
            // This cache is never used to perform a paste.
            let _ = self.clipboard_reader.try_send(());
        }
    }
    fn message(&self, message: impl Into<slint::SharedString>) {
        self.show_message(message.into(), false);
    }
    /// A failed operation (access denied and the like): the line flashes red for a moment.
    fn fail(&self, message: impl Into<slint::SharedString>) {
        self.show_message(message.into(), true);
    }
    fn show_message(&self, message: slint::SharedString, error: bool) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_message(message);
            ui.set_message_error(error);
        }
    }
    fn data(&self, p: usize) -> Arc<Snapshot> {
        self.panes[p].model.data.borrow().clone()
    }
    fn saved(&self, p: usize) -> Saved {
        let data = self.data(p);
        let selection = self.panes[p].model.selection.borrow().clone();
        Saved {
            path: data.dir.clone(),
            current: selection
                .current
                .and_then(|i| data.rows.get(i))
                .map(|e| e.path.clone()),
            anchor: selection
                .anchor
                .and_then(|i| data.rows.get(i))
                .map(|e| e.path.clone()),
            selection,
        }
    }
    fn selected_paths(&self, p: usize) -> Vec<PathBuf> {
        let data = self.data(p);
        let selection = self.panes[p].model.selection.borrow();
        data.rows
            .iter()
            .filter(|e| selection.contains(&e.path))
            .map(|e| e.path.as_ref().clone())
            .collect()
    }
    fn active(&mut self, p: usize) {
        if p != self.active {
            self.previous = self.active;
        }
        self.active = p;
        if let Some(ui) = self.ui.upgrade() {
            ui.set_active_pane(p as i32);
            ui.set_active_hidden(self.config.show_hidden[p]);
        }
    }
    fn busy(&self, p: usize, busy: bool) {
        let set = move |ui: slint::Weak<App>, busy| {
            if let Some(ui) = ui.upgrade() {
                match p {
                    0 => ui.set_p0_busy(busy),
                    1 => ui.set_p1_busy(busy),
                    2 => ui.set_p2_busy(busy),
                    _ => ui.set_p3_busy(busy),
                }
            }
        };
        let timer = &self.panes[p].busy;
        if !busy {
            timer.stop();
            set(self.ui.clone(), false);
        } else if !timer.running() {
            let ui = self.ui.clone();
            timer.start(slint::TimerMode::SingleShot, BUSY_DELAY, move || {
                set(ui.clone(), true)
            });
        }
    }
    fn set_path(&self, p: usize, path: &Path) {
        if let Some(ui) = self.ui.upgrade() {
            let path = pathinput::display(path).into();
            match p {
                0 => ui.set_p0_path(path),
                1 => ui.set_p1_path(path),
                2 => ui.set_p2_path(path),
                _ => ui.set_p3_path(path),
            }
        }
    }
    fn arm_listing_timeout(&self, p: usize, delay: Duration) {
        let generation = self.panes[p].generation;
        self.panes[p]
            .deadline
            .start(slint::TimerMode::SingleShot, delay, move || {
                if let Some(c) = CONTROLLER.with(|c| c.borrow().clone()) {
                    c.borrow_mut().listing_timed_out(p, generation);
                }
            });
    }
    fn listing_timed_out(&mut self, p: usize, generation: u64) {
        let pane = &mut self.panes[p];
        if pane.generation != generation || pane.pending.is_none() {
            return;
        }
        let idle = pane.listing_progress.lock().unwrap().elapsed();
        if idle < LISTING_TIMEOUT {
            self.arm_listing_timeout(p, LISTING_TIMEOUT - idle);
            return;
        }
        let comparing = matches!(pane.pending, Some(Mode::CompareRefresh));
        let filter_failed = pane.pending_filter.is_some();
        // Invalidate late replies; keep the last successful listing and its history.
        pane.invalidate_listing();
        pane.pending = None;
        pane.stale = false;
        pane.deadline.stop();
        let can_retry = pane
            .worker
            .recover(&mut pane.retiring_worker, || Worker::new(p));
        self.busy(p, false);
        if comparing {
            self.fail_compare_refresh();
        } else {
            self.resume_compare_alignment(p);
        }
        self.paint(p);
        self.flush_found(p, false);
        if filter_failed {
            self.restore_filter_input(p);
        }
        recovery::record(format!(
            "listing timeout: pane={}, generation={generation}, worker_slot_available={can_retry}, last_folder={}",
            p + 1,
            shown(&self.data(p).dir)
        ));
        self.fail(if filter_failed {
            "時間切れのためフィルターを適用できませんでした。条件を入力し直してください"
        } else if can_retry {
            "フォルダの応答がありません。接続を確認して F5 で再試行するか、別のフォルダを開いてください"
        } else {
            "フォルダの応答がなく、予備の読み込み枠も使用中です。接続が戻ってから F5 で再試行してください"
        });
    }
    /// Panes shown by the current layout.
    fn visible(&self) -> usize {
        self.config.panes
    }
    /// View > 2 / 3 / 4 panes. A hidden active pane hands focus to the first one.
    /// `columns`: the 3-pane layout with three tall panes side by side (else stacked).
    fn set_layout(&mut self, count: usize, columns: bool) {
        self.config.panes = count.clamp(2, 4);
        self.config.three_columns = columns;
        if let Err(e) = self.save_config() {
            self.fail(format!("設定を保存できません: {e}"));
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_pane_count(self.config.panes as i32);
            ui.set_three_columns(columns);
        }
        if self.active >= self.config.panes {
            self.active(0);
        }
        if self
            .compare
            .as_ref()
            .is_some_and(|c| c.panes[1] >= self.config.panes)
        {
            self.end_compare(None);
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.invoke_focus_pane(self.active as i32);
        }
        let shape = match (self.config.panes, columns) {
            (3, false) => "（縦並び）",
            (3, true) => "（横並び）",
            _ => "",
        };
        self.message(format!("{}ペイン{shape}", self.config.panes));
    }
    fn toggle_attributes(&mut self) {
        self.toggle_column(3);
    }
    /// View > 列: size, date, time, attributes, type (saved).
    fn toggle_column(&mut self, column: usize) {
        if let Some(shown) = self.config.columns.get_mut(column) {
            *shown = !*shown;
        }
        if let Err(e) = self.save_config() {
            self.fail(format!("設定を保存できません: {e}"));
        }
        self.sync_columns();
    }
    fn sync_columns(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let [size, date, time, attr, kind] = self.config.columns;
            ui.set_columns(Columns {
                size,
                date,
                time,
                attr,
                kind,
            });
        }
    }
    /// Selected entries, or the entry under the cursor when nothing is selected.
    fn targets(&self, p: usize) -> Vec<PathBuf> {
        let selected = self.selected_paths(p);
        if !selected.is_empty() || self.panes[p].model.special.get().is_some() {
            return selected;
        }
        let data = self.data(p);
        let current = self.panes[p].model.selection.borrow().current;
        current
            .and_then(|i| data.rows.get(i))
            .map(|e| vec![e.path.as_ref().clone()])
            .unwrap_or_default()
    }
    /// Edit > 絶対パスのコピー / ファイル名のコピー: one per line.
    fn copy_text(&mut self, p: usize, names: bool) {
        let lines: Vec<String> = self
            .targets(p)
            .iter()
            .map(|path| {
                if names {
                    path.file_name()
                        .map_or(String::new(), |n| n.to_string_lossy().into_owned())
                } else {
                    pathinput::display(path)
                }
            })
            .collect();
        if lines.is_empty() {
            self.message("項目が選択されていません");
            return;
        }
        let text = lines.join("\r\n");
        let result = self
            .ui
            .upgrade()
            .and_then(|ui| hwnd(&ui))
            .ok_or_else(|| "ウィンドウがまだ準備できていません".to_string())
            .and_then(|h| shell::set_clipboard_text(h, &text));
        match result {
            Ok(()) => self.message(format!(
                "{}件の{}をコピーしました",
                lines.len(),
                if names { "ファイル名" } else { "パス" }
            )),
            Err(e) => self.fail(e),
        }
    }
    /// Puts text on the clipboard and says so (or why not) on the history line.
    fn clipboard_text(&self, text: &str, done: &str) {
        let result = self
            .ui
            .upgrade()
            .and_then(|ui| hwnd(&ui))
            .ok_or_else(|| "ウィンドウがまだ準備できていません".to_string())
            .and_then(|h| shell::set_clipboard_text(h, text));
        match result {
            Ok(()) => self.message(done),
            Err(e) => self.fail(e),
        }
    }
    /// Edit > 同じ拡張子をすべて選択: the extension of the item under the cursor.
    fn select_same_extension(&mut self, p: usize) {
        let data = self.data(p);
        let model = self.panes[p].model.clone();
        let Some(current) = model
            .selection
            .borrow()
            .current
            .filter(|_| model.special.get().is_none())
        else {
            return;
        };
        let Some(entry) = data.rows.get(current).filter(|e| !e.directory) else {
            return;
        };
        let ext = entry.ext.to_lowercase();
        let paths: Vec<_> = data
            .rows
            .iter()
            .filter(|e| !e.directory && e.ext.to_lowercase() == ext)
            .map(|e| e.path.clone())
            .collect();
        let count = paths.len();
        let mut selection = Selection::only(paths);
        selection.current = Some(current);
        selection.anchor = Some(current);
        *model.selection.borrow_mut() = selection;
        self.repaint(p);
        let label = if ext.is_empty() {
            "拡張子なし".to_string()
        } else {
            format!(".{ext}")
        };
        self.message(format!("{label} を{count}件選択"));
    }
    /// Scrolls entry `index` into view (model rows are shifted by the ".." row; the first
    /// entry also reveals "..", so Home shows the top of the list).
    fn reveal(&self, p: usize, index: usize) {
        let model = &self.panes[p].model;
        let row = if index == 0 && model.compare.borrow().is_none() {
            0
        } else {
            model.entry_row(index)
        };
        self.reveal_row(p, row);
    }
    fn reveal_row(&self, p: usize, row: usize) {
        let model = &self.panes[p].model;
        if model.show_page_of(row) {
            model.notify.reset();
        }
    }
    /// Page size follows the list height (window resize, font size).
    fn page_resized(&mut self, p: usize, size: usize) {
        let model = self.panes[p].model.clone();
        if size == 0 || size == model.page_size.get() {
            return;
        }
        model.page_size.set(size);
        model.show_page_of(self.cursor_row(p));
        model.notify.reset();
        self.repaint(p);
    }
    /// Global row of the cursor.
    fn cursor_row(&self, p: usize) -> usize {
        let model = &self.panes[p].model;
        match model.special.get() {
            Some(special) => model.special_row(special),
            None => model
                .selection
                .borrow()
                .current
                .map_or(0, |i| model.entry_row(i)),
        }
    }
    /// Mouse wheel: one page per notch, the cursor moves along.
    /// On the first or last page there is no page to turn to, and the cursor stays put.
    fn page_step(&mut self, p: usize, forward: bool, ctrl: bool) {
        self.active(p);
        let model = &self.panes[p].model;
        let (page, rows, cursor) = (
            model.page_size.get().max(1),
            model.total(),
            self.cursor_row(p),
        );
        if rows == 0
            || (!forward && cursor < page)
            || (forward && cursor / page == (rows - 1) / page)
        {
            return;
        }
        let key = if forward {
            slint::platform::Key::RightArrow
        } else {
            slint::platform::Key::LeftArrow
        };
        let mut event = slint::language::KeyEvent::default();
        event.text = key.into();
        event.modifiers.control = ctrl;
        self.key(p, event);
    }
    /// Breadcrumb segments ("D:", "Game", ...) and the ancestor each one opens.
    fn crumbs(dir: &Path) -> Vec<(String, PathBuf)> {
        let mut crumbs: Vec<_> = dir
            .ancestors()
            .map(|a| {
                let label = a.file_name().map_or_else(
                    || display(a).trim_end_matches('\\').to_string(),
                    |n| listing::visible(&n.to_string_lossy()).into_owned(),
                );
                (label, a.to_path_buf())
            })
            .collect();
        crumbs.reverse();
        crumbs
    }
    fn info(&self, p: usize) -> PaneInfo {
        let data = self.data(p);
        let volume = data
            .volume
            .as_ref()
            .filter(|_| !self.demo && !self.config.drives_in_toolbar);
        let folders = data.rows.iter().filter(|e| e.directory).count();
        let total: u64 = data
            .rows
            .iter()
            .filter(|e| !e.directory)
            .map(|e| e.size)
            .sum();
        let selected = self.panes[p].model.selection.borrow().count();
        let (widest_name, widest_kind) = self.panes[p].model.widest();
        PaneInfo {
            widest_name: widest_name.into(),
            widest_kind: widest_kind.into(),
            folders: folders.to_string().into(),
            files: (data.rows.len() - folders).to_string().into(),
            total: listing::format_size(total).into(),
            volume: volume.map_or(String::new(), |v| v.label.clone()).into(),
            free: volume
                .map_or(String::new(), |v| listing::format_size(v.free))
                .into(),
            selected: if selected > 0 {
                selected.to_string()
            } else {
                String::new()
            }
            .into(),
            filter: self.panes[p]
                .filter
                .as_ref()
                .filter(|_| self.compare_side(p).is_none())
                .map_or(String::new(), |(text, _)| text.clone())
                .into(),
            search: self.panes[p]
                .found
                .as_ref()
                .map_or(String::new(), |f| f.text.clone())
                .into(),
            compare: self.compare_summary(p).into(),
            duplicates: self.panes[p]
                .model
                .duplicates
                .borrow()
                .as_ref()
                .map_or_else(String::new, duplicates::Scan::summary)
                .into(),
            incomplete: data.incomplete,
            page: {
                let (page, pages) = self.panes[p].model.pages();
                if pages > 1 {
                    format!("{page}/{pages}")
                } else {
                    String::new()
                }
                .into()
            },
        }
    }
    fn repaint(&self, p: usize) {
        self.paint(p);
        self.sync_compared_cursor(p);
    }
    fn paint(&self, p: usize) {
        if let Some(ui) = self.ui.upgrade() {
            // Update the rows of the page in place; a reset would destroy mouse/double-click state.
            let model = &self.panes[p].model;
            model.discard_stale_duplicates();
            // The cursor moved (or the listing changed): the full-name tip goes at once.
            let cursor = (
                Arc::as_ptr(&model.data.borrow()) as usize,
                model.selection.borrow().current,
                model.special.get(),
                model.page_start.get(),
            );
            if self.panes[p].painted.replace(Some(cursor)) != Some(cursor) {
                ui.invoke_hide_tip(p as i32);
            }
            let pane = &self.panes[p];
            // Until the listing commits, repaint still sees the previous snapshot.
            if pane.pending.is_none() && !pane.wsl_paused {
                pane.worker
                    .request_icons(pane.generation, model.page_icons());
            }
            for i in 0..model.row_count() {
                model.notify.row_changed(i);
            }
            let info = self.info(p);
            match p {
                0 => ui.set_p0_info(info),
                1 => ui.set_p1_info(info),
                2 => ui.set_p2_info(info),
                _ => ui.set_p3_info(info),
            }
        }
    }
    fn navigate(&mut self, p: usize, path: PathBuf, mode: Mode) {
        if matches!(
            mode,
            Mode::New(_) | Mode::Back | Mode::Forward | Mode::Return(..) | Mode::Refresh
        ) {
            self.clear_duplicates(p);
        }
        if self.compare_side(p).is_some() && !matches!(mode, Mode::CompareRefresh) {
            self.cancel_compare_refresh();
        }
        self.stop_search(p);
        let pane = &mut self.panes[p];
        if pane.pending_path != path {
            pane.stale = false;
        }
        if mode.opens_folder() {
            pane.navigation += 1;
        }
        pane.fallback = None;
        self.submit_listing(p, path, None, mode);
    }
    fn submit_listing(
        &mut self,
        p: usize,
        path: PathBuf,
        source: Option<Arc<Snapshot>>,
        mode: Mode,
    ) {
        self.submit_listing_with_filter(p, path, source, mode, None);
    }
    fn submit_listing_with_filter(
        &mut self,
        p: usize,
        path: PathBuf,
        source: Option<Arc<Snapshot>>,
        mode: Mode,
        filter_change: Option<Option<Filter>>,
    ) {
        let automatic = source.is_none() && matches!(mode, Mode::Automatic);
        let show_hidden = self.config.show_hidden[p];
        let pane = &self.panes[p];
        let filter_change = filter_change.or_else(|| {
            if pane.pending_path == path && self.keeps_listing_filter(p, &mode) {
                pane.pending_filter
                    .as_ref()
                    .map(|change| change.desired().clone())
            } else {
                None
            }
        });
        let filter = match &filter_change {
            Some(desired) => desired.as_ref().map(|(_, pattern)| pattern),
            None => self.listing_filter(p, &mode),
        }
        .cloned();
        let pane = &mut self.panes[p];
        pane.generation += 1;
        pane.pending = Some(mode);
        pane.pending_filter = filter_change.map(FilterChange::Applying);
        pane.pending_path.clone_from(&path);
        pane.pending_order = (pane.column, pane.descending);
        pane.listing_progress = Arc::new(Mutex::new(Instant::now()));
        pane.worker.submit(Job {
            progress: pane.listing_progress.clone(),
            generation: pane.generation,
            path,
            source,
            column: pane.column,
            descending: pane.descending,
            show_hidden,
            filter,
            automatic,
        });
        self.busy(p, true);
        self.arm_listing_timeout(p, LISTING_TIMEOUT);
    }
    fn keeps_listing_filter(&self, p: usize, mode: &Mode) -> bool {
        self.compare_side(p).is_none() && !mode.opens_folder()
    }

    fn listing_filter(&self, p: usize, mode: &Mode) -> Option<&listing::Pattern> {
        if !self.keeps_listing_filter(p, mode) {
            return None;
        }
        self.panes[p].filter.as_ref().map(|(_, filter)| filter)
    }
    fn typed_path(&mut self, p: usize, text: String) {
        self.active(p);
        if text.contains('\0') {
            self.fail(pathinput::NUL_ERROR);
            return;
        }
        // Keep the actual directory when accepting the displayed path as-is.
        // Its name can contain literal percent signs or non-Unicode text.
        let current = &self.data(p).dir;
        if !text.is_empty() && text == pathinput::display(current) {
            self.navigate(p, current.clone(), Mode::New(None));
            return;
        }
        let text = pathinput::trim(&text);
        // shell:Desktop and the like: the Shell resolves them, off the UI thread (a known
        // folder can be redirected to the network).
        if text
            .get(..6)
            .is_some_and(|s| s.eq_ignore_ascii_case("shell:"))
        {
            self.panes[p].fallback = None;
            self.panes[p].navigation += 1;
            let navigation = self.panes[p].navigation;
            let name = text.replace('/', "\\");
            std::thread::spawn(move || {
                post(Reply::ShellFolder(
                    p,
                    navigation,
                    shell::shell_folder(&name),
                ))
            });
            return;
        }
        let path = match pathinput::expand(text) {
            Ok(path) => path,
            Err(error) => {
                self.fail(error);
                return;
            }
        };
        let path = if path.is_absolute() {
            path
        } else {
            self.data(p).dir.join(path)
        };
        self.navigate(p, path, Mode::New(None));
    }
    fn command(&mut self, p: usize, c: i32) {
        self.active(p);
        let data = self.data(p);
        match c {
            0 => {
                if let Some(saved) = self.panes[p].back.last() {
                    self.navigate(p, saved.path.clone(), Mode::Back);
                }
            }
            1 => {
                if let Some(saved) = self.panes[p].forward.last() {
                    self.navigate(p, saved.path.clone(), Mode::Forward);
                }
            }
            // In search results ".." and F5 go back to the folder and search again.
            2 if self.panes[p].found.is_some() => self.close_found(p),
            3 if self.panes[p].found.is_some() => {
                let text = self.panes[p]
                    .found
                    .as_ref()
                    .map(|f| f.text.clone())
                    .unwrap_or_default();
                self.search_tree(p, &text);
            }
            2 => {
                if let Some(parent) = data.dir.parent() {
                    self.navigate(
                        p,
                        parent.to_path_buf(),
                        Mode::New(Some(Arc::new(data.dir.clone()))),
                    );
                }
            }
            3 if self.compare_side(p).is_some() => self.refresh_compare(),
            3 => self.navigate(p, data.dir.clone(), Mode::Refresh),
            4 => self.set_path(p, &data.dir),
            _ => {}
        }
    }
    fn sort(&mut self, p: usize, column: usize) {
        if self.compare_side(p).is_some() {
            self.message("比較中は名前順で表示します");
            return;
        }
        if self.panes[p]
            .pending
            .as_ref()
            .is_some_and(|m| !matches!(m, Mode::Sort))
        {
            return;
        }
        let pane = &mut self.panes[p];
        pane.descending = if pane.column == column {
            !pane.descending
        } else {
            false
        };
        pane.column = column;
        let order = if pane.descending { "降順" } else { "昇順" };
        let key = ["名前", "サイズ", "更新日時", "拡張子"][column.min(3)];
        self.rearrange(p);
        self.message(format!("{key}の{order}で並べ替え"));
    }
    /// Sorts and filters the entries already in memory again (no disk read).
    fn rearrange(&mut self, p: usize) {
        self.rearrange_with_filter(p, None);
    }
    fn rearrange_with_filter(&mut self, p: usize, change: Option<Option<Filter>>) {
        let source = self.data(p);
        self.submit_listing_with_filter(p, source.dir.clone(), Some(source), Mode::Sort, change);
    }
    /// Breadcrumb click: open that ancestor with the folder we came from focused.
    fn crumb(&mut self, p: usize, i: usize) {
        self.active(p);
        let crumbs = Self::crumbs(&self.data(p).dir);
        let Some((_, target)) = crumbs.get(i) else {
            return;
        };
        let focus = crumbs.get(i + 1).map(|(_, path)| Arc::new(path.clone()));
        self.navigate(p, target.clone(), Mode::New(focus));
    }
    /// Toolbar places (desktop, documents, pictures, videos, music) open in the active pane.
    /// Toolbar Home: the active pane's start folder (panes 3 and 4 share the left and right
    /// ones, as at startup).
    fn home(&mut self) {
        let p = self.active;
        let side = p % 2;
        let start = self.config.start[side]
            .clone()
            .map_or_else(|| default_start(side).map_err(|e| e.to_string()), Ok);
        match start {
            Ok(path) => self.navigate(p, path, Mode::New(None)),
            Err(e) => self.fail(e),
        }
    }
    fn place(&mut self, i: usize) {
        match self.config.place(i) {
            Some(path) => self.navigate(self.active, path, Mode::New(None)),
            None => self.message("このフォルダは設定されていません"),
        }
    }
    /// The panel header: the CLI, what the agent may write, and the run's state.
    /// Reloads the shown folders when the affected folders are unknown or watches were lost.
    fn refresh_shown(&mut self, except: Option<usize>) {
        self.refresh_visible(except, false);
    }
    fn refresh_visible(&mut self, except: Option<usize>, on_focus: bool) {
        for p in 0..self.visible() {
            let dir = self.data(p).dir.clone();
            if Some(p) == except
                // A focus change alone must not restart a recursive comparison.
                || (on_focus && self.compare_side(p).is_some())
                || dir.as_os_str().is_empty()
                || self.panes[p].found.is_some()
            {
                continue;
            }
            self.reload_or_mark_stale(p, dir, Mode::Automatic);
        }
    }
    fn reload_or_mark_stale(&mut self, p: usize, dir: PathBuf, mode: Mode) {
        if self.panes[p].pending.is_some() {
            self.panes[p].stale = true;
        } else {
            self.navigate(p, dir, mode);
        }
    }
    fn refresh_changed_folders(
        &mut self,
        changes: &ChangedFolders,
        mode: impl Fn(usize, &Path, &Pane) -> Mode,
    ) {
        let visible = self.visible();
        for p in 0..self.panes.len() {
            if self.panes[p].found.is_none() && changes.invalidates(&self.data(p).dir) {
                self.panes[p].watch = None;
                let empty = self.clear_listing_rows(p);
                self.compare_listing_changed(p, false, &empty);
            }
            let pane = &self.panes[p];
            if pane.found.is_some()
                && pane
                    .pending
                    .as_ref()
                    .is_none_or(|mode| matches!(mode, Mode::Sort))
            {
                continue;
            }
            let data = pane.model.data.borrow();
            let folder = if pane.pending.is_some() {
                &pane.pending_path
            } else {
                &data.dir
            };
            if folder.as_os_str().is_empty()
                || !(changes.affects(folder) || (changes.unknown_sources && p < visible))
            {
                continue;
            }
            let mode = mode(p, folder, pane);
            let folder = folder.clone();
            drop(data);
            if changes.invalidates(&folder) && pane.pending.is_some() {
                match pane.pending.clone().unwrap() {
                    Mode::CompareRefresh => self.refresh_compare(),
                    Mode::Sort => self.navigate(p, folder, mode),
                    pending => self.submit_listing(p, folder, None, pending),
                }
            } else if matches!(mode, Mode::Made(_)) {
                self.navigate(p, folder, mode);
            } else {
                self.reload_or_mark_stale(p, folder, mode);
            }
        }
    }
    /// A replaced or removed tree can leave the current path unreadable. Keep the path
    /// and history for retry, but discard rows that could now point at different items.
    fn clear_listing_rows(&self, p: usize) -> Arc<Snapshot> {
        let pane = &self.panes[p];
        let model = &pane.model;
        let old = model.data.borrow();
        let data = Arc::new(Snapshot::with_filter(
            old.dir.clone(),
            Vec::new(),
            old.volume.clone(),
            self.listing_filter(p, &Mode::Sort),
        ));
        drop(old);
        *model.data.borrow_mut() = data.clone();
        *model.selection.borrow_mut() = Selection::default();
        model
            .special
            .set((data.offset() == 1).then_some(Special::Parent));
        model.page_start.set(0);
        model.notify.reset();
        self.paint(p);
        data
    }
    fn file_done(&mut self, completion: FileCompletion) {
        let FileCompletion {
            changes,
            search_root,
            outcome,
        } = completion;
        self.operations -= 1;
        let selection = match outcome {
            FileOutcome::Paste(p, dir, targets, result) => {
                match result {
                    Ok(outcome) => {
                        let verb = if outcome.moved { "移動" } else { "コピー" };
                        let failed =
                            outcome.missed || outcome.inside > 0 || !outcome.kept.is_empty();
                        let message = if outcome.cancelled {
                            "貼り付けを取り消しました".to_string()
                        } else if outcome.aborted {
                            format!("{verb}は途中で中止されました")
                        } else if outcome.missed {
                            format!("{verb}できなかった項目があります → {}", shown(&dir))
                        } else if outcome.inside > 0 {
                            format!(
                                "フォルダをその中へは貼り付けられないため{}件をスキップしました → {}",
                                outcome.inside,
                                shown(&dir)
                            )
                        } else if outcome.skipped {
                            format!("{verb}しました（一部スキップ） → {}", shown(&dir))
                        } else {
                            format!("{verb}しました → {}", shown(&dir))
                        };
                        self.show_message(shell::with_kept(message, &outcome.kept).into(), failed);
                    }
                    Err(e) => self.fail(format!("貼り付けできません: {e}")),
                }
                FileSelection::Paste(p, dir, Arc::new(targets))
            }
            FileOutcome::Delete { result, answered } => {
                if !answered {
                    self.confirming -= 1;
                }
                match result {
                    Ok(false) => self.message("削除しました"),
                    Ok(true) => self.message("削除は中止またはスキップを含みます"),
                    Err(e) => self.fail(format!("削除できません: {e}")),
                }
                FileSelection::Preserve
            }
            FileOutcome::Name(p, dir, result) => match result {
                Ok(path) => {
                    self.message(format!("完了: {}", shown(&path)));
                    if search_root.is_none() {
                        FileSelection::Name(p, dir, path)
                    } else {
                        FileSelection::Preserve
                    }
                }
                Err(e) => {
                    self.fail(format!("できませんでした: {e}"));
                    FileSelection::Preserve
                }
            },
        };
        self.invalidate_searches(&changes, search_root.as_deref());
        self.refresh_changed_folders(&changes, |index, folder, pane| match &selection {
            FileSelection::Paste(p, dir, targets) if *p == index && folder == dir => {
                if targets.is_empty() {
                    Mode::Refresh
                } else {
                    Mode::Pasted(targets.clone())
                }
            }
            // An ordinary refresh can be replaced to keep the result selected.
            FileSelection::Name(p, dir, path)
                if *p == index
                    && folder == dir
                    && pane.model.data.borrow().dir == *dir
                    && pane.pending.as_ref().is_none_or(|mode| {
                        matches!(
                            mode,
                            Mode::Refresh | Mode::Automatic | Mode::Sort | Mode::Made(_)
                        )
                    }) =>
            {
                Mode::Made(path.clone())
            }
            _ => Mode::Automatic,
        });
    }
    fn resumed(&mut self) {
        self.render_rebuild.request("system resume");
        recovery::record(
            "system resumed; rearming folder watches and refreshing visible panes".into(),
        );
        let visible = self.visible();
        for pane in self.panes.iter_mut().take(visible) {
            // A remote watch handle can outlive the connection it watched.
            pane.watch = None;
        }
        self.refresh_shown(None);
        if let Some(ui) = self.ui.upgrade() {
            ui.window().request_redraw();
            use slint::winit_030::WinitWindowAccessor;
            // Bypass Slint's pending-redraw coalescing and frame throttle once.
            ui.window()
                .with_winit_window(|window| window.request_redraw());
        }
    }
    fn handle(&mut self, reply: Reply) {
        match reply {
            Reply::Duplicates(p, stop, result) => self.duplicates_done(p, stop, result),
            Reply::ClipboardFiles(sequence, files) => {
                if sequence == shell::clipboard_sequence() {
                    self.clipboard_sequence = Some(sequence);
                    self.set_clipboard_marks(files);
                }
            }
            Reply::AutomaticSkipped(p, generation, reason) => {
                if self.panes[p].generation != generation {
                    return;
                }
                let pane = &mut self.panes[p];
                let filter_failed = pane.pending_filter.take().is_some();
                pane.pending = None;
                pane.stale = false;
                pane.deadline.stop();
                pane.watch = None;
                pane.wsl_paused = true;
                self.busy(p, false);
                self.resume_compare_alignment(p);
                if filter_failed {
                    self.restore_filter_input(p);
                    self.fail(format!("フィルターを適用できません: {reason}"));
                } else {
                    self.message(reason);
                }
            }
            Reply::Resumed => self.resumed(),
            Reply::RecoverRendering(reason) => {
                recovery::record(format!("render recovery requested: {reason}"));
                self.render_rebuild.request(reason);
            }
            Reply::Listing(p, generation, result) => self.complete(p, generation, result),
            Reply::Finder(p, session, event) => self.finder_event(p, session, event),
            Reply::Changed(p, dir) => {
                // Search results stay as found; F5 searches again.
                if self.data(p).dir != dir || self.panes[p].found.is_some() {
                    return;
                }
                self.reload_or_mark_stale(p, dir, Mode::Automatic);
            }
            Reply::Ask(p, question, reply) => self.ask(p, question, reply),
            Reply::FileDone(completion) => self.file_done(completion),
            Reply::Deleting => self.confirming -= 1,
            Reply::Icons(p, generation) => {
                if self.panes[p].generation == generation {
                    self.repaint(p);
                }
            }
            Reply::Drives(_) if self.demo => {}
            Reply::Drives(drives) => self.set_drives(drives),
            Reply::Menu(ctxmenu::Response { pane: p, outcome }) => {
                if p >= self.panes.len() {
                    return;
                }
                match outcome {
                    ctxmenu::Outcome::Paste(dir) => self.paste_into(p, Some(dir)),
                    ctxmenu::Outcome::Rename(path) => self.open_name(p, NameKind::Rename(path)),
                    ctxmenu::Outcome::Done => self.refresh_shown(None),
                    ctxmenu::Outcome::Failed(e) => {
                        self.fail(format!("メニューを実行できません: {e}"))
                    }
                }
            }
            Reply::Picked(pick, path) => self.folder_picked(pick, path),
            Reply::Agent(id, event) => self.agent_event(id, event),
            Reply::AgentVersion(generation, version) => {
                self.agent_version_received(generation, version);
            }
            Reply::MemoryBaseline(result) => {
                self.agent.reading_baseline = false;
                match result {
                    Ok(text) => self.accept_initial_memory(text),
                    Err(error) => self.fail(error),
                }
            }
            Reply::MemoryRestored(result) => self.memory_restored(result),
            Reply::AgentFound(hint) => {
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_settings_agent_detected(hint.into());
                }
            }
            Reply::Opened(result) => {
                if let Err(e) = result {
                    self.fail(format!("開けません: {e}"));
                }
            }
            Reply::ShellFolder(p, navigation, _) if self.panes[p].navigation != navigation => {}
            Reply::ShellFolder(p, _, result) => match result {
                Ok(Some(path)) => self.navigate(p, path, Mode::New(None)),
                Ok(None) => {}
                Err(e) => self.fail(format!("開けません: {e}")),
            },
            Reply::Props(id, info) => self.props_info(id, info),
            Reply::Hash(id, hashing) => self.props_hash(id, hashing),
            Reply::Usage(id, measuring) => self.props_usage(id, measuring),
        }
    }
    fn complete(&mut self, p: usize, generation: u64, result: Result<Arc<Snapshot>, String>) {
        if generation != self.panes[p].generation {
            return;
        }
        self.panes[p].deadline.stop();
        if matches!(self.panes[p].pending, Some(Mode::CompareRefresh)) {
            self.complete_compare_refresh(p, result);
            return;
        }
        let Some(mode) = self.panes[p].pending.take() else {
            return;
        };
        let filter_change = self.panes[p].pending_filter.take();
        let pane = &self.panes[p];
        let applying = match &filter_change {
            Some(FilterChange::Applying(desired)) => Some(desired),
            _ => None,
        };
        let focus_list = mode.opens_folder();
        if let Ok(data) = &result {
            let queued = match &filter_change {
                Some(FilterChange::Queued(desired))
                    if !focus_list && self.compare_side(p).is_none() =>
                {
                    Some(desired)
                }
                _ => None,
            };
            let change = queued.or(applying);
            if queued.is_some()
                || pane.pending_order != (pane.column, pane.descending)
                || (applying.is_none()
                    && self.listing_filter(p, &mode).is_some()
                    && data.unfiltered.is_none())
            {
                // Apply a queued filter or an order restored after comparison to this read.
                self.submit_listing_with_filter(
                    p,
                    data.dir.clone(),
                    Some(data.clone()),
                    mode,
                    change.cloned(),
                );
                return;
            }
        }
        let reloaded = !matches!(&mode, Mode::Sort);
        self.busy(p, false);
        let data = match result {
            Ok(data) => data,
            Err(e) => {
                if filter_change.is_some() {
                    self.restore_filter_input(p);
                }
                // A remembered folder that is gone: the drive's root instead.
                if let Some(root) = self.panes[p].fallback.take() {
                    self.navigate(p, root, Mode::New(None));
                    return;
                }
                self.resume_compare_alignment(p);
                self.paint(p);
                self.flush_found(p, false);
                if filter_change.is_some() {
                    self.fail(format!("フィルターを適用できません: {e}"));
                } else {
                    self.fail(format!("フォルダを開けません: {e}"));
                }
                return;
            }
        };
        if reloaded && std::mem::take(&mut self.panes[p].wsl_paused) {
            self.message(if shell::wsl_distribution(&data.dir).is_some() {
                "WSLに再接続しました"
            } else {
                ""
            });
        }
        if focus_list {
            // The job for an opened folder ran without the filter.
            self.panes[p].filter = None;
        } else if let Some(desired) = applying {
            let had = self.panes[p].filter.is_some();
            self.panes[p].filter.clone_from(desired);
            self.filter_message(p, had);
        }
        let old = self.saved(p);
        if reloaded {
            self.panes[p].found = None;
        }
        let changed = old.path != data.dir;
        if changed && reloaded {
            // Shift+letter returns to the folder (and cursor) last shown on that drive.
            if let Some(drive) = drive_of(&old.path) {
                self.config
                    .drive_dirs
                    .insert(drive.clone(), old.path.clone());
                self.drive_cursors.insert(drive, old.current.clone());
            }
            if let Some(drive) = drive_of(&data.dir) {
                self.config
                    .drive_dirs
                    .insert(drive.clone(), data.dir.clone());
                self.drive_cursors.remove(&drive);
            }
        }
        self.panes[p].fallback = None;
        let pane = &mut self.panes[p];
        let (reveal, special) = pane.apply_listing(mode, old, &data);
        if !pane.wsl_paused
            && (changed
                || !pane.watch.as_ref().is_some_and(shell::Watch::is_alive)
                || (reloaded && shell::wsl_distribution(&data.dir).is_some()))
        {
            let dir = data.dir.clone();
            pane.watch = shell::watch(data.dir.clone(), move || {
                post(Reply::Changed(p, dir.clone()));
            });
        }
        let stale = std::mem::take(&mut pane.stale);
        if changed || focus_list {
            self.set_path(p, &data.dir);
        }
        self.update_listing_navigation(p, &data.dir, focus_list);
        if let Some(i) = reveal {
            self.reveal(p, i);
        }
        if let Some(special) = special {
            self.reveal_row(p, self.panes[p].model.special_row(special));
        }
        self.repaint(p);
        self.compare_listing_changed(p, changed, &data);
        if stale {
            self.navigate(p, data.dir.clone(), Mode::Automatic);
        }
        // Results that came in during a sort or filter of the search results.
        self.flush_found(p, true);
    }
    fn update_listing_navigation(&self, p: usize, dir: &Path, focus_list: bool) {
        if let Some(ui) = self.ui.upgrade() {
            let crumbs: Vec<slint::SharedString> = Self::crumbs(dir)
                .into_iter()
                .map(|(label, _)| label.into())
                .collect();
            let crumbs = ModelRc::new(slint::VecModel::from(crumbs));
            match p {
                0 => ui.set_p0_crumbs(crumbs),
                1 => ui.set_p1_crumbs(crumbs),
                2 => ui.set_p2_crumbs(crumbs),
                _ => ui.set_p3_crumbs(crumbs),
            }
            if focus_list && self.active == p {
                ui.invoke_focus_pane(p as i32);
            }
        }
    }
    /// `row` is a model row. kind: 0 press, 1 release, 2 double click, 3 right click.
    fn pointer(&mut self, p: usize, row: usize, ctrl: bool, shift: bool, kind: i32) {
        self.active(p);
        let row = row + self.panes[p].model.page_start.get();
        let data = self.data(p);
        let model = self.panes[p].model.clone();
        let index = match model.slot(row) {
            None => return,
            Some(Slot::Entry(index)) => index,
            Some(slot) => {
                // "..", a drive or an empty compare row: a click puts the cursor there
                // (a plain click clears the selection).
                let special = match slot {
                    Slot::Drive(i) => Special::Drive(i),
                    Slot::Gap => Special::Gap(row),
                    _ => Special::Parent,
                };
                match kind {
                    0 | 3 => {
                        model.special.set(Some(special));
                        if !ctrl && !shift {
                            let mut selection = model.selection.borrow_mut();
                            selection.clear();
                            selection.anchor = None;
                        }
                        self.repaint(p);
                        if kind == 3 {
                            let target = match special {
                                Special::Drive(i) => {
                                    ctxmenu::Target::Items(vec![self.drives[i].root.clone()])
                                }
                                Special::Parent | Special::Gap(_) => {
                                    ctxmenu::Target::Background(data.dir.clone())
                                }
                            };
                            self.show_menu(p, target, shift, None);
                        }
                    }
                    2 => self.enter_special(p, special),
                    _ => {}
                }
                return;
            }
        };
        model.leave_special(row, kind == 0 && shift);
        let mut selection = model.selection.borrow_mut();
        match kind {
            0 => selection.select(&data.rows, index, ctrl, shift, true),
            1 => selection.release(&data.rows),
            2 => {
                drop(selection);
                self.activate(p, index);
                return;
            }
            3 => {
                // Right click: an unselected item becomes the selection, as in Explorer.
                if !selection.contains(&data.rows[index].path) {
                    selection.select(&data.rows, index, false, false, false);
                }
                selection.current = Some(index);
                drop(selection);
                self.repaint(p);
                let items = self.selected_paths(p);
                self.show_menu(p, ctxmenu::Target::Items(items), shift, None);
                return;
            }
            4 => {
                // Pressing a selected item kept the selection whole: drag all of it.
                selection.deferred = None;
                if !selection.contains(&data.rows[index].path) {
                    selection.select(&data.rows, index, false, false, false);
                }
                drop(selection);
                self.repaint(p);
                self.drag_out(p);
                return;
            }
            _ => {}
        }
        drop(selection);
        self.repaint(p);
    }
    /// Starts the system drag loop after this callback returns: it runs a modal message loop,
    /// during which other callbacks need the controller.
    fn drag_out(&mut self, p: usize) {
        let paths = self.selected_paths(p);
        if let Some(probe) = &mut self.drag_probe {
            *probe = paths;
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let (Some(hwnd), false) = (hwnd(&ui), paths.is_empty()) else {
            return;
        };
        let ui = ui.as_weak();
        let result = dnd::defer(hwnd, move || {
            let _origin = dnd::Origin::new(p);
            let result = shell::drag_out(&paths);
            let Some(ui) = ui.upgrade() else { return };
            // The drag loop took the button release: the row still counts as pressed.
            let (x, y) = shell::cursor_in(hwnd);
            let scale = ui.window().scale_factor();
            let position = slint::LogicalPosition::new(x as f32 / scale, y as f32 / scale);
            let button = slint::platform::PointerEventButton::Left;
            ui.window()
                .dispatch_event(slint::platform::WindowEvent::PointerReleased { position, button });
            if let Err(e) = result {
                ui.set_message(format!("ドラッグできません: {e}").into());
                ui.set_message_error(true);
            }
        });
        if let Err(error) = result {
            self.fail(format!("ドラッグを開始できません: {error}"));
        }
    }
    /// Drive buttons and Shift+letter share the remembered folder and cursor.
    fn open_drive(&mut self, p: usize, root: PathBuf) {
        let drive = drive_of(&root);
        // The last folder is shared across panes, even when this pane already
        // shows the same drive (possibly at a different folder).
        let last = drive
            .as_ref()
            .and_then(|drive| self.config.drive_dirs.get(drive).cloned());
        match last {
            Some(dir) => {
                let cursor = drive
                    .as_ref()
                    .and_then(|drive| self.drive_cursors.get(drive))
                    .cloned()
                    .flatten();
                self.navigate(p, dir, Mode::New(cursor));
                self.panes[p].fallback = Some(root);
            }
            None => self.navigate(p, root, Mode::New(None)),
        }
    }
    /// Enter / double click on "..", or on a drive in the drive list.
    fn enter_special(&mut self, p: usize, special: Special) {
        match special {
            Special::Parent => self.command(p, 2),
            Special::Drive(i) => {
                if let Some(drive) = self.drives.get(i) {
                    let root = drive.root.clone();
                    self.open_drive(p, root);
                }
            }
            Special::Gap(_) => {}
        }
    }
    fn show_menu(
        &mut self,
        p: usize,
        target: ctxmenu::Target,
        extended: bool,
        verb: Option<&'static str>,
    ) {
        let owner = self
            .ui
            .upgrade()
            .and_then(|ui| hwnd(&ui))
            .map_or(0, |h| h.0 as isize);
        match &self.menus {
            Some(menus) => menus.show(ctxmenu::Request {
                pane: p,
                target,
                owner,
                extended,
                verb,
            }),
            None => self.fail("コンテキストメニューを開けません"),
        }
    }
    /// Right click on the empty part of the list: the folder background menu.
    /// Alt+Enter: enyFile's properties of one item (props.rs), else Windows'.
    fn properties(&mut self, p: usize) {
        let drive = matches!(self.panes[p].model.special.get(), Some(Special::Drive(_)));
        if drive || !self.open_props(p) {
            self.windows_properties(p);
        }
    }
    /// Alt+Shift+Enter: the Windows Properties of the selection, else of the cursor item; on
    /// ".." the folder shown, on a drive row that drive.
    fn windows_properties(&mut self, p: usize) {
        let data = self.data(p);
        let target = match self.panes[p].model.special.get() {
            Some(Special::Drive(i)) if self.panes[p].model.selection.borrow().count() == 0 => {
                match self.drives.get(i) {
                    Some(drive) => ctxmenu::Target::Items(vec![drive.root.clone()]),
                    None => return,
                }
            }
            _ => match self.targets(p) {
                items if items.is_empty() => ctxmenu::Target::Background(data.dir.clone()),
                items => ctxmenu::Target::Items(items),
            },
        };
        if matches!(&target, ctxmenu::Target::Background(dir) if dir.as_os_str().is_empty()) {
            return;
        }
        self.show_menu(p, target, false, Some("properties"));
    }
    /// A terminal in the folder shown: Windows Terminal when installed, else PowerShell.
    fn open_terminal(&mut self, p: usize) {
        let dir = self.data(p).dir.clone();
        if dir.as_os_str().is_empty() {
            return self.message("フォルダを開いてから実行してください");
        }
        let dir = match shell::os_path(&dir) {
            Ok(dir) => dir,
            Err(e) => return self.fail(e),
        };
        self.message(format!("ターミナルを開きます: {}", shown(&dir)));
        // Looking along PATH and starting a process can wait on slow drives.
        std::thread::spawn(move || {
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            let terminal = std::env::var_os("PATH")
                .into_iter()
                .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
                // A relative entry (".") would pick up a wt.exe in our working folder.
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join("wt.exe"))
                .find(|wt| wt.is_file());
            // The folder goes in as the working folder, never as text Windows Terminal would
            // parse (";" separates its commands).
            let result = match terminal {
                Some(wt) => std::process::Command::new(wt)
                    .args(["-d", "."])
                    .current_dir(&dir)
                    .spawn(),
                // By full path: a bare name is looked up next to enyfile.exe first.
                None => std::process::Command::new(
                    shell::system_dir().join(r"WindowsPowerShell\v1.0\powershell.exe"),
                )
                .arg("-NoLogo")
                .current_dir(&dir)
                .creation_flags(CREATE_NEW_CONSOLE)
                .spawn(),
            };
            post(Reply::Opened(
                result
                    .map(drop)
                    .map_err(|e| format!("ターミナルを起動できません: {e}")),
            ));
        });
    }
    /// An Explorer window on the folder shown.
    fn open_explorer(&mut self, p: usize) {
        let dir = self.data(p).dir.clone();
        if dir.as_os_str().is_empty() {
            return self.message("フォルダを開いてから実行してください");
        }
        // ShellExecute can wait on slow drives.
        std::thread::spawn(move || post(Reply::Opened(shell::explore(&dir))));
    }
    fn blank_menu(&mut self, p: usize, extended: bool) {
        self.active(p);
        let dir = self.data(p).dir.clone();
        if !dir.as_os_str().is_empty() {
            self.show_menu(p, ctxmenu::Target::Background(dir), extended, None);
        }
    }
    /// Name dialog for rename (F2), new file (Ctrl+N) or new folder (F7).
    fn open_name(&mut self, p: usize, kind: NameKind) {
        let data = self.data(p);
        if data.dir.as_os_str().is_empty() {
            return;
        }
        // Search results come from many folders: rename only, in the item's own folder.
        let dir = match &kind {
            NameKind::Rename(path) => path
                .parent()
                .map_or_else(|| data.dir.clone(), Path::to_path_buf),
            _ if self.panes[p].found.is_some() => {
                self.message("検索結果では作成できません（Esc で戻る）");
                return;
            }
            _ => data.dir.clone(),
        };
        let mut taken: HashSet<String> = data
            .rows
            .iter()
            .filter(|e| e.path.parent() == Some(dir.as_path()))
            .map(|e| e.name_fold.clone())
            .collect();
        let unique = |name: &str, folder: bool, taken: &HashSet<String>| {
            if taken.contains(&name.to_lowercase()) {
                paste::auto_name(name, folder, taken)
            } else {
                name.to_string()
            }
        };
        let (title, initial, folder) = match &kind {
            NameKind::Rename(path) => {
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                taken.remove(&name.to_lowercase());
                let folder = data
                    .rows
                    .iter()
                    .find(|entry| entry.path.as_ref() == path)
                    .is_some_and(|entry| entry.directory);
                ("名前の変更", name, folder)
            }
            NameKind::NewFile => (
                "新規ファイル",
                unique("新しいテキスト ドキュメント.txt", false, &taken),
                false,
            ),
            NameKind::NewFolder => ("新規フォルダ", unique("新しいフォルダ", true, &taken), true),
        };
        let stem = paste::stem_len(&initial, folder);
        self.naming = Some(Naming {
            pane: p,
            dir,
            kind,
            search_root: self.panes[p].found.as_ref().map(|found| found.root.clone()),
            taken,
        });
        if let Some(ui) = self.ui.upgrade() {
            ui.set_name_title(title.into());
            ui.set_name_initial(initial.into());
            ui.set_name_stem(stem as i32);
            ui.set_name_open(true);
            ui.invoke_focus_name();
        }
        self.apply_opacity();
    }
    fn name_error(&self, name: &str) -> &'static str {
        self.naming
            .as_ref()
            .and_then(|n| paste::name_error(name, &n.taken))
            .unwrap_or("")
    }
    fn name_done(&mut self, ok: bool, name: String) {
        if ok && !self.name_error(&name).is_empty() {
            return;
        }
        let Some(naming) = self.naming.take() else {
            return;
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_name_open(false);
            ui.invoke_focus_pane(naming.pane as i32);
        }
        self.apply_opacity();
        if !ok {
            return;
        }
        let Naming {
            pane,
            dir,
            kind,
            search_root,
            ..
        } = naming;
        if let NameKind::Rename(old) = &kind
            && old.file_name().is_some_and(|n| n == name.as_str())
        {
            return;
        }
        self.operations += 1;
        let fallback_dir = dir.clone();
        let smoke_gate = smoke::take_naming_gate();
        let worker = std::thread::Builder::new().spawn(move || {
            if let Some(gate) = smoke_gate {
                let _ = gate.recv();
            }
            let (result, changes) = run_naming(kind, &dir, &name);
            post(Reply::name(pane, dir, search_root, changes, result));
        });
        if let Err(error) = worker {
            self.handle(Reply::name(
                pane,
                fallback_dir,
                None,
                ChangedFolders::default(),
                Err(error.to_string()),
            ));
        }
    }
    /// Refresh the drive buttons or pane rows from the same drive snapshot.
    fn set_drives(&mut self, drives: Arc<Vec<Drive>>) {
        self.drives = drives;
        let drives = if self.config.drives_in_toolbar {
            if let Some(ui) = self.ui.upgrade() {
                let buttons: Vec<_> = self
                    .drives
                    .iter()
                    .map(|drive| DriveButton {
                        letter: drive_of(&drive.root).unwrap_or_default().into(),
                        icon: rows::icon_image(&drive.icon),
                        name: listing::visible(&drive.name).as_ref().into(),
                        capacity: if drive.total == 0 {
                            "容量情報を取得できません".into()
                        } else {
                            format!(
                                "空き {} / 合計 {}（使用 {}）",
                                listing::format_size(drive.free),
                                listing::format_size(drive.total),
                                listing::format_size(drive.total.saturating_sub(drive.free)),
                            )
                            .into()
                        },
                        used: if drive.total == 0 {
                            -1.0
                        } else {
                            drive.total.saturating_sub(drive.free) as f32 / drive.total as f32
                        },
                    })
                    .collect();
                let model = ui.get_drive_buttons();
                if model.row_count() == buttons.len()
                    && model
                        .iter()
                        .zip(&buttons)
                        .all(|(old, new)| old.letter == new.letter)
                {
                    for (i, button) in buttons.into_iter().enumerate() {
                        model.set_row_data(i, button);
                    }
                } else {
                    ui.set_drive_buttons(ModelRc::new(slint::VecModel::from(buttons)));
                }
            }
            Arc::new(Vec::new())
        } else {
            if let Some(ui) = self.ui.upgrade() {
                ui.set_drive_buttons(ModelRc::default());
            }
            self.drives.clone()
        };
        for (p, pane) in self.panes.iter().enumerate() {
            let model = &pane.model;
            let same_count = model.drives.borrow().len() == drives.len();
            *model.drives.borrow_mut() = drives.clone();
            let cursor_removed =
                matches!(model.special.get(), Some(Special::Drive(i)) if i >= drives.len());
            if cursor_removed {
                let data = model.data.borrow();
                model
                    .special
                    .set((data.rows.is_empty() && data.offset() == 1).then_some(Special::Parent));
                model
                    .selection
                    .borrow_mut()
                    .select_current_if_empty(&data.rows);
            }
            // Compared panes show no drive list.
            if model.compare.borrow().is_some() {
                continue;
            }
            if same_count {
                // Only the numbers changed: update those rows in place (keeps click state).
                let data = model.data.borrow();
                let start = data.offset() + data.rows.len();
                let page = model.page_start.get()..model.page_start.get() + model.row_count();
                for i in 0..drives.len() {
                    if page.contains(&(start + i)) {
                        model.notify.row_changed(start + i - page.start);
                    }
                }
            } else {
                if cursor_removed || model.page_start.get() >= model.total() {
                    model.show_page_of(self.cursor_row(p));
                }
                model.notify.reset();
                self.paint(p);
            }
        }
    }
    /// Alt+Z: show or hide hidden files (saved in the config).
    /// Alt+Z: hidden files on or off for one pane (saved).
    fn toggle_hidden(&mut self, p: usize) {
        self.config.show_hidden[p] = !self.config.show_hidden[p];
        if let Err(e) = self.save_config() {
            self.fail(format!("設定を保存できません: {e}"));
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_active_hidden(self.config.show_hidden[self.active]);
        }
        let side = if p == 0 { "左" } else { "右" };
        let state = if self.config.show_hidden[p] {
            "表示"
        } else {
            "非表示"
        };
        self.message(format!("隠しファイルを{state}（{side}ペイン）"));
        if let Some(text) = self.panes[p].found.as_ref().map(|f| f.text.clone()) {
            self.search_tree(p, &text);
            return;
        }
        self.panes[p].finder = None;
        let dir = self.data(p).dir.clone();
        if !dir.as_os_str().is_empty() {
            self.navigate(p, dir, Mode::Refresh);
        }
    }
    /// Path bar > パスのコピー.
    fn copy_path(&mut self, p: usize) {
        let path = display(&self.data(p).dir);
        let result = self
            .ui
            .upgrade()
            .and_then(|ui| hwnd(&ui))
            .ok_or_else(|| "ウィンドウがまだ準備できていません".to_string())
            .and_then(|h| shell::set_clipboard_text(h, &path));
        match result {
            Ok(()) => self.message(format!("パスをコピー: {path}")),
            Err(e) => self.fail(e),
        }
    }
    /// Dialogs (settings, name, properties, paste conflicts) are always shown opaque, and an
    /// open menu a step more opaque than the window; the configured opacity returns when they close.
    fn apply_opacity(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if let Some(h) = hwnd(&ui) {
            let opacity = if ui.get_settings_open()
                || ui.get_name_open()
                || ui.get_props_open()
                || ui.get_ask_open()
                || ui.get_memory_open()
                || ui.get_bookmark_editing()
            {
                1.0
            } else if ui.get_open_menu() >= 0 || ui.get_bookmarks_open() {
                (self.config.opacity + 0.1).min(1.0)
            } else {
                self.config.opacity
            };
            shell::set_opacity(h, opacity);
        }
    }
    fn activate(&mut self, p: usize, index: usize) {
        if self.panes[p].pending.is_some() {
            return;
        }
        let data = self.data(p);
        let Some(entry) = data.rows.get(index) else {
            return;
        };
        if entry.directory && shell::is_junction(&entry.path) {
            let path = entry.path.as_ref().clone();
            std::thread::spawn(move || post(Reply::Opened(shell::explore(&path))));
        } else if entry.directory {
            self.navigate(p, entry.path.as_ref().clone(), Mode::New(None));
        } else if entry.ext.eq_ignore_ascii_case("lnk") {
            let path = entry.path.as_ref().clone();
            self.panes[p].navigation += 1;
            let navigation = self.panes[p].navigation;
            std::thread::spawn(move || match shell::shortcut_folder(&path) {
                Ok(Some(folder)) => post(Reply::ShellFolder(p, navigation, Ok(Some(folder)))),
                Ok(None) => post(Reply::Opened(shell::open(&path))),
                Err(error) => post(Reply::ShellFolder(p, navigation, Err(error))),
            });
        } else {
            let path = entry.path.as_ref().clone();
            std::thread::spawn(move || post(Reply::Opened(shell::open(&path))));
        }
    }
    fn copy(&mut self, p: usize, cut: bool) {
        let paths = self.selected_paths(p);
        if paths.is_empty() {
            self.message("項目が選択されていません");
            return;
        }
        let result = self
            .ui
            .upgrade()
            .and_then(|ui| hwnd(&ui))
            .ok_or_else(|| "ウィンドウがまだ準備できていません".to_string())
            .and_then(|h| shell::set_clipboard(h, &paths, cut));
        match result {
            Ok(sequence) => {
                self.clipboard_sequence = Some(sequence);
                self.set_clipboard_marks(Arc::new(clipmark::Files::new(&paths, cut)));
                // No reread of our fully rendered write. The regular sequence check
                // picks up external changes, including changes immediately after closing.
                self.message(format!(
                    "{}件を{}しました",
                    paths.len(),
                    if cut { "切り取り" } else { "コピー" }
                ));
            }
            Err(e) => self.fail(e),
        }
    }
    fn paste(&mut self, p: usize) {
        self.paste_into(p, None);
    }
    /// `dir`: a folder chosen from a context menu; otherwise the pane's folder.
    fn paste_into(&mut self, p: usize, dir: Option<PathBuf>) {
        let data = self.data(p);
        if data.dir.as_os_str().is_empty() {
            return;
        }
        if !self.asking.is_empty() {
            return;
        }
        if self.panes[p].found.is_some() && dir.as_ref().is_none_or(|d| *d == data.dir) {
            self.message("検索結果には貼り付けできません（Esc で戻る）");
            return;
        }
        let dir = dir.unwrap_or_else(|| data.dir.clone());
        self.operations += 1;
        self.message(format!("貼り付け中 → {}", shown(&dir)));
        let fallback_dir = dir.clone();
        let worker = smoke::file_worker_start()
            .and_then(|()| std::thread::Builder::new().spawn(move || paste_job(p, dir)));
        if let Err(error) = worker {
            self.handle(Reply::paste(
                p,
                fallback_dir,
                HashSet::new(),
                ChangedFolders::default(),
                Err(error.to_string()),
            ));
        }
    }
    fn ask(&mut self, p: usize, question: paste::Question, reply: AnswerTx) {
        self.asking.push_back((p, question, reply));
        if self.asking.len() == 1 {
            self.show_question();
        }
    }
    fn show_question(&mut self) {
        let Some((_, q, _)) = self.asking.front() else {
            if let Some(ui) = self.ui.upgrade() {
                ui.set_ask_open(false);
                ui.invoke_focus_pane(self.active as i32);
            }
            self.apply_opacity();
            return;
        };
        let detail = |m: &paste::Meta, newer: bool| {
            let kind = if m.folder_link {
                "リンク（結合はリンク先に作用）".to_string()
            } else if m.directory {
                "フォルダ".to_string()
            } else {
                format!("{} バイト", m.size)
            };
            let date = jiff::ZonedDateTime::try_from(m.modified).map_or_else(
                |_| "—".into(),
                |local| local.strftime("%Y-%m-%d %H:%M:%S").to_string(),
            );
            format!(
                "{kind}  ·  {date}{}",
                if newer { "  （新しい）" } else { "" }
            )
        };
        let name = listing::visible(&q.target.file_name().unwrap().to_string_lossy()).into_owned();
        let info = AskInfo {
            kind: match q.kind {
                paste::Kind::File => 0,
                paste::Kind::Folder => 1,
                paste::Kind::Mismatch => 2,
                paste::Kind::Planned => 3,
            },
            stem: paste::stem_len(&q.auto_name, q.from.directory) as i32,
            existing_path: shown(&q.target).into(),
            existing_detail: q.to.as_ref().map_or_else(
                || "項目の情報を取得できません".into(),
                |to| detail(to, to.modified > q.from.modified).into(),
            ),
            incoming_label: if q.moved {
                "移動する項目:"
            } else {
                "コピーする項目:"
            }
            .into(),
            incoming_path: shown(&q.source).into(),
            incoming_detail: detail(
                &q.from,
                q.to.as_ref()
                    .is_some_and(|to| q.from.modified > to.modified),
            )
            .into(),
            rename: q.auto_name.clone().into(),
            name: name.into(),
            identified: q.identified,
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_ask(info);
            ui.set_ask_open(true);
            ui.invoke_focus_ask();
        }
        self.apply_opacity();
    }
    fn validate(&self, name: &str) -> &'static str {
        self.asking
            .front()
            .and_then(|(_, q, _)| paste::name_error(name, &q.taken))
            .unwrap_or("")
    }
    fn answer(&mut self, code: i32, name: String, all: bool) {
        use paste::{Answer, Kind};
        let Some((_, q, _)) = self.asking.front() else {
            return;
        };
        let answer = match (code, q.kind) {
            (0, Kind::File) => Answer::Overwrite,
            (1, Kind::File) => Answer::Newer,
            (2, _) => Answer::Skip,
            (3, _) if self.validate(&name).is_empty() => Answer::Rename(name),
            (4, Kind::Folder) if q.identified => Answer::Merge,
            (5, Kind::Folder) if q.identified => Answer::Replace,
            (6, _) => Answer::Cancel,
            _ => return,
        };
        let (_, _, reply) = self.asking.pop_front().unwrap();
        let _ = reply.send((answer, all));
        self.show_question();
    }
    fn delete(&mut self, p: usize, permanent: bool) {
        // Wait for the current confirmation before opening another delete dialog.
        if self.confirming > 0 {
            return;
        }
        let paths = self.selected_paths(p);
        if paths.is_empty() {
            self.message("項目が選択されていません");
            return;
        }
        let search_root = self.panes[p].found.as_ref().map(|found| found.root.clone());
        let panes: Vec<_> = self
            .panes
            .iter()
            .enumerate()
            .map(|(i, pane)| {
                format!(
                    "pane={} folder={:?} pending={} watch={} search={}",
                    i + 1,
                    pane.model.data.borrow().dir,
                    pane.pending.is_some(),
                    pane.watch.as_ref().is_some_and(shell::Watch::is_alive),
                    pane.found.is_some()
                )
            })
            .collect();
        recovery::record(format!(
            "delete: UI request; pane={} operations={} confirming={}; {}",
            p + 1,
            self.operations,
            self.confirming,
            panes.join("; ")
        ));
        self.operations += 1;
        self.confirming += 1;
        let worker = smoke::file_worker_start().and_then(|()| {
            std::thread::Builder::new().spawn(move || {
                use std::sync::atomic::{AtomicBool, Ordering};
                let mut changes = ChangedFolders::default();
                let answered = Arc::new(AtomicBool::new(false));
                let yes = answered.clone();
                let result = shell::delete(
                    &paths,
                    permanent,
                    move || {
                        yes.store(true, Ordering::Relaxed);
                        post(Reply::Deleting);
                    },
                    &mut changes,
                );
                let answered = answered.load(Ordering::Relaxed);
                post(Reply::delete(
                    changes,
                    search_root.filter(|_| answered),
                    result,
                    answered,
                ))
            })
        });
        if let Err(error) = worker {
            self.handle(Reply::delete(
                ChangedFolders::default(),
                None,
                Err(error.to_string()),
                false,
            ));
        }
    }

    fn key(&mut self, p: usize, event: slint::language::KeyEvent) -> bool {
        // The Shell confirmation may take a moment to receive keyboard focus.
        if self.confirming > 0 {
            return true;
        }
        self.active(p);
        self.key_command(p, &event) || self.key_in_listing(p, &event)
    }

    fn layout_shortcut(&mut self, count: usize) {
        let columns = count == 3 && !(self.config.panes == 3 && self.config.three_columns);
        self.set_layout(count, columns);
    }

    fn key_command(&mut self, p: usize, event: &slint::language::KeyEvent) -> bool {
        use slint::platform::Key;
        let is = |k: Key| event.text == slint::SharedString::from(k);
        let ctrl = event.modifiers.control;
        let shift = event.modifiers.shift;
        let alt = event.modifiers.alt;
        let letter = event.text.to_lowercase();
        if ctrl && shift && !alt && is(Key::F12) {
            self.render_rebuild.request("manual Ctrl+Shift+F12");
            self.message(RENDER_PENDING);
            return true;
        }
        if is(Key::Tab) {
            // Next shown pane, in order.
            let other = (p + 1) % self.visible();
            self.active(other);
            if let Some(ui) = self.ui.upgrade() {
                ui.invoke_focus_pane(other as i32);
            }
            return true;
        }
        // Shift+F1..F12: the bookmarks from the top (the menu shows each one's key).
        if shift && !ctrl && !alt {
            let keys = [
                Key::F1,
                Key::F2,
                Key::F3,
                Key::F4,
                Key::F5,
                Key::F6,
                Key::F7,
                Key::F8,
                Key::F9,
                Key::F10,
                Key::F11,
                Key::F12,
            ];
            if let Some(i) = keys.into_iter().position(is) {
                self.open_bookmark(i);
                return true;
            }
        }
        // Ctrl+Shift+2 / 3 / 4: layouts. 3 again switches stacked <-> side by side.
        // Shift turns the digit into a symbol on most layouts (JP: " #  US: @ # 197121.
        if ctrl && shift && !alt {
            let layout = match letter.as_str() {
                "2" | "\"" | "@" => Some(2),
                "3" | "#" => Some(3),
                "4" | "$" => Some(4),
                _ => None,
            };
            if let Some(count) = layout {
                self.layout_shortcut(count);
                return true;
            }
        }
        if ctrl && !shift && !alt && letter == "d" {
            if !event.repeat {
                self.toggle_duplicates(p);
            }
            return true;
        }
        // Ctrl+Shift+D: compare with the pane active before, only differences, off.
        if ctrl && shift && !alt && letter == "d" {
            self.toggle_compare();
            return true;
        }
        // Ctrl+Shift+N/S/T/E: sort by name, size, time, extension; again for reverse order.
        if ctrl && shift && !alt {
            let column = match letter.as_str() {
                "n" => Some(0),
                "s" => Some(1),
                "t" => Some(2),
                "e" => Some(3),
                _ => None,
            };
            if let Some(column) = column {
                self.sort(p, column);
                return true;
            }
        }
        // Ctrl+F search, Ctrl+Shift+F filter, Ctrl+Alt+Shift+F search below this folder,
        // Ctrl+G / Ctrl+Shift+G next / previous match.
        if ctrl && alt && shift && letter == "f" {
            self.open_find(p, 3);
            return true;
        }
        if ctrl && !alt && letter == "f" {
            self.open_find(p, if shift { 2 } else { 1 });
            return true;
        }
        if ctrl && !alt && letter == "g" {
            self.find_next(p, !shift);
            return true;
        }
        if ctrl && !alt && !shift {
            match letter.as_str() {
                "1" => {
                    self.home();
                    return true;
                }
                "2" | "3" | "4" | "5" | "6" => {
                    self.place((letter.as_bytes()[0] - b'2') as usize);
                    return true;
                }
                _ => {}
            }
        }
        if ctrl && !alt {
            match letter.as_str() {
                "l" => {
                    if let Some(ui) = self.ui.upgrade() {
                        ui.invoke_focus_address(p as i32);
                    }
                    return true;
                }
                "c" => {
                    self.copy(p, false);
                    return true;
                }
                "x" => {
                    self.copy(p, true);
                    return true;
                }
                "v" => {
                    self.paste(p);
                    return true;
                }
                // Ctrl+@ (its own key on JIS keyboards; some layouts report NUL with Ctrl).
                "@" | "\u{0}" if !shift => {
                    self.open_terminal(p);
                    return true;
                }
                "i" if !shift => {
                    self.toggle_agent();
                    return true;
                }
                "a" => {
                    self.panes[p]
                        .model
                        .selection
                        .borrow_mut()
                        .select_all(self.data(p).positions.clone());
                    self.repaint(p);
                    return true;
                }
                _ => {}
            }
        }
        if ctrl && !alt && letter == "n" {
            self.open_name(p, NameKind::NewFile);
            return true;
        }
        if is(Key::F7) {
            self.open_name(p, NameKind::NewFolder);
            return true;
        }
        if alt && !ctrl && letter == "z" {
            self.toggle_hidden(p);
            return true;
        }
        if is(Key::Delete) && !ctrl && !alt {
            self.delete(p, shift);
            return true;
        }
        if is(Key::F5) {
            self.command(p, 3);
            return true;
        }
        if alt && !ctrl && !shift {
            if matches!(letter.as_str(), "n" | "p") {
                self.copy_text(p, letter == "n");
                return true;
            }
            // Alt+F / E / W / T: the menu bar's access keys.
            let menu = match letter.as_str() {
                "f" => Some(0),
                "e" => Some(1),
                "w" => Some(2),
                "t" => Some(3),
                _ => None,
            };
            if let (Some(menu), Some(ui)) = (menu, self.ui.upgrade()) {
                ui.invoke_key_menu(menu);
                return true;
            }
        }
        if alt && is(Key::LeftArrow) {
            self.command(p, 0);
            return true;
        }
        if alt && is(Key::RightArrow) {
            self.command(p, 1);
            return true;
        }
        if (alt && is(Key::UpArrow)) || is(Key::Backspace) {
            self.command(p, 2);
            return true;
        }
        if is(Key::Escape) {
            if self.clear_duplicates(p) {
                return true;
            }
            if self.compare_side(p).is_some() {
                self.end_compare(None);
                return true;
            }
            if self.panes[p].filter.is_some() {
                self.set_filter(p, "");
                return true;
            }
            if self.panes[p].found.is_some() {
                self.close_found(p);
                return true;
            }
            self.panes[p].model.selection.borrow_mut().clear();
            self.panes[p].prefix.clear();
            self.repaint(p);
            return true;
        }
        false
    }

    fn key_in_listing(&mut self, p: usize, event: &slint::language::KeyEvent) -> bool {
        use slint::platform::Key;
        let data = self.data(p);
        let is = |k: Key| event.text == slint::SharedString::from(k);
        let ctrl = event.modifiers.control;
        let shift = event.modifiers.shift;
        let alt = event.modifiers.alt;
        let letter = event.text.to_lowercase();
        // The cursor moves over model rows: "..", the entries, then the drives.
        let model = self.panes[p].model.clone();
        let rows = model.total();
        if rows == 0 {
            return false;
        }
        let entries = data.rows.len();
        // With no entry to rest on, the cursor sits on ".." or the first drive.
        let comparing = model.compare.borrow().is_some();
        let special = model.special.get().or_else(|| {
            (entries == 0).then(|| match () {
                _ if comparing => Special::Gap(0),
                _ if data.offset() == 1 => Special::Parent,
                _ => Special::Drive(0),
            })
        });
        let current = model
            .selection
            .borrow()
            .current
            .unwrap_or(0)
            .min(entries.saturating_sub(1));
        if is(Key::Return) && alt {
            if shift {
                self.windows_properties(p);
            } else {
                self.properties(p);
            }
            return true;
        }
        if is(Key::Return) {
            match special {
                Some(special) => self.enter_special(p, special),
                None => self.activate(p, current),
            }
            return true;
        }
        if is(Key::F2) {
            if special.is_none() && entries > 0 {
                let path = data.rows[current].path.as_ref().clone();
                self.open_name(p, NameKind::Rename(path));
            }
            return true;
        }
        let cursor = match special {
            Some(special) => model.special_row(special),
            None => model.entry_row(current),
        };
        let page = model.page_size.get().max(1);
        let target = if comparing && (is(Key::UpArrow) || is(Key::DownArrow)) {
            let next = if is(Key::UpArrow) {
                cursor
                    .checked_sub(1)
                    .and_then(|row| model.entry_toward(row, 0))
            } else {
                (cursor + 1 < rows)
                    .then(|| model.entry_toward(cursor + 1, rows - 1))
                    .flatten()
            };
            if next.is_none() {
                self.panes[p].prefix.clear();
                return true;
            }
            next
        } else if is(Key::UpArrow) {
            Some(cursor.saturating_sub(1))
        } else if is(Key::DownArrow) {
            Some((cursor + 1).min(rows - 1))
        } else if is(Key::Home) {
            Some(0)
        } else if is(Key::End) {
            Some(rows - 1)
        } else if is(Key::PageUp) {
            let start = model.page_start.get();
            Some(if cursor == start {
                start.saturating_sub(page)
            } else {
                start
            })
        } else if is(Key::PageDown) {
            let end = (model.page_start.get() + page - 1).min(rows - 1);
            Some(if cursor == end {
                (end + page).min(rows - 1)
            } else {
                end
            })
        } else if is(Key::LeftArrow) && cursor < page {
            // No page before: Left steps up a row (Right steps down on the last page).
            Some(cursor.saturating_sub(1))
        } else if is(Key::RightArrow) && cursor / page == (rows - 1) / page {
            Some((cursor + 1).min(rows - 1))
        } else if is(Key::LeftArrow) {
            Some(cursor.saturating_sub(page))
        } else if is(Key::RightArrow) {
            Some((cursor + page).min(rows - 1))
        } else {
            None
        };
        if let Some(mut row) = target {
            self.panes[p].prefix.clear();
            // Shift extends over entries only: a move that would end on "..", a drive or a
            // comparison gap stops at the last entry on the way (Shift+End: the last entry).
            if shift && !matches!(model.slot(row), Some(Slot::Entry(_))) {
                row = model.entry_toward(row, cursor).unwrap_or(row);
            }
            match model.slot(row) {
                Some(Slot::Entry(index)) => {
                    model.leave_special(row, shift);
                    let mut selection = model.selection.borrow_mut();
                    selection.select(&data.rows, index, ctrl, shift, false);
                    drop(selection);
                    self.reveal_row(p, row);
                }
                Some(slot) => {
                    model.special.set(Some(match slot {
                        Slot::Drive(i) => Special::Drive(i),
                        Slot::Gap => Special::Gap(row),
                        _ => Special::Parent,
                    }));
                    if !ctrl && !shift {
                        let mut selection = model.selection.borrow_mut();
                        selection.clear();
                        selection.anchor = None;
                    }
                    self.reveal_row(p, row);
                }
                None => {}
            }
            self.repaint(p);
            return true;
        }
        if special.is_some() && event.text == " " {
            return true;
        }
        if event.text == " " {
            let mut selection = self.panes[p].model.selection.borrow_mut();
            if ctrl {
                selection.toggle_current(&data.rows);
            } else {
                selection.select(&data.rows, current, false, shift, false);
            }
            drop(selection);
            self.repaint(p);
            return true;
        }
        // Shift+letter: that drive, when it exists (otherwise the letter searches names).
        if shift
            && !ctrl
            && !alt
            && letter.len() == 1
            && letter.chars().all(|c| c.is_ascii_alphabetic())
        {
            let prefix = format!("{}:", letter.to_uppercase());
            if let Some(root) = self
                .drives
                .iter()
                .find(|d| d.root.to_string_lossy().starts_with(&prefix))
                .map(|d| d.root.clone())
            {
                self.open_drive(p, root);
                return true;
            }
        }
        if !ctrl && !alt && is_key_text(&event.text) {
            let pane = &mut self.panes[p];
            if pane.typed.elapsed() > Duration::from_millis(900) {
                pane.prefix.clear();
            }
            let cycle = pane.prefix == letter;
            if !cycle {
                pane.prefix.push_str(&letter);
            }
            pane.typed = Instant::now();
            let start = if cycle { current + 1 } else { current };
            if let Some(index) = (0..data.rows.len())
                .map(|offset| (start + offset) % data.rows.len())
                .find(|&i| data.rows[i].name_fold.starts_with(&pane.prefix))
            {
                pane.model.special.set(None);
                pane.model
                    .selection
                    .borrow_mut()
                    .select(&data.rows, index, false, false, false);
                self.reveal(p, index);
                self.repaint(p);
            }
            return true;
        }
        false
    }
}

impl Reply {
    fn paste(
        pane: usize,
        dir: PathBuf,
        targets: HashSet<OsString>,
        changes: ChangedFolders,
        result: Result<PasteOutcome, String>,
    ) -> Self {
        Self::FileDone(FileCompletion {
            changes,
            search_root: None,
            outcome: FileOutcome::Paste(pane, dir, targets, result),
        })
    }

    fn delete(
        changes: ChangedFolders,
        search_root: Option<PathBuf>,
        result: Result<bool, String>,
        answered: bool,
    ) -> Self {
        Self::FileDone(FileCompletion {
            changes,
            search_root,
            outcome: FileOutcome::Delete { result, answered },
        })
    }

    fn name(
        pane: usize,
        dir: PathBuf,
        search_root: Option<PathBuf>,
        changes: ChangedFolders,
        result: Result<Arc<PathBuf>, String>,
    ) -> Self {
        Self::FileDone(FileCompletion {
            changes,
            search_root,
            outcome: FileOutcome::Name(pane, dir, result),
        })
    }
}

fn run_naming(
    kind: NameKind,
    dir: &Path,
    name: &str,
) -> (Result<Arc<PathBuf>, String>, ChangedFolders) {
    let target = dir.join(name);
    let mut changes = ChangedFolders::default();
    let rename = matches!(kind, NameKind::Rename(_));
    let result = match kind {
        NameKind::Rename(old) => shell::rename(&old, name, &mut changes),
        NameKind::NewFolder => std::fs::create_dir(&target).map_err(|e| e.to_string()),
        NameKind::NewFile => std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map(|_| ())
            .map_err(|e| e.to_string()),
    };
    if !rename && result.is_ok() {
        changes.include(dir);
        changes.resolve_folders();
    }
    (result.map(|()| Arc::new(target)), changes)
}

/// Folders that changed or may have changed once execution started.
/// Empty with known scope means the operation had no filesystem effects.
#[derive(Default)]
struct ChangedFolders {
    folders: HashSet<PathBuf>,
    // Trees whose old contents or paths may no longer be valid.
    subtrees: HashSet<PathBuf>,
    // Shell items without file paths can have sources we cannot identify.
    unknown_sources: bool,
}

impl ChangedFolders {
    fn for_delete(items: &[PathBuf]) -> Self {
        let mut changes = Self::default();
        for item in items {
            changes.include_invalidated_item(item);
        }
        changes.resolve_folders();
        changes
    }

    fn include_invalidated_item(&mut self, item: &Path) {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        };
        self.include_parent(item);
        if let Ok(metadata) = std::fs::symlink_metadata(item) {
            let attributes = metadata.file_attributes();
            if attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                self.subtrees.insert(shell::shell_path(item));
                // An operation on a link invalidates its own path, not the target tree.
                if attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
                    && let Ok(resolved) = std::fs::canonicalize(item)
                {
                    self.subtrees.insert(shell::shell_path(&resolved));
                }
            }
        }
    }

    fn include_parent(&mut self, item: &Path) {
        if let Some(parent) = item.parent() {
            self.include(parent);
        }
    }

    fn include(&mut self, folder: &Path) {
        self.folders.insert(folder.to_path_buf());
    }

    fn affects(&self, folder: &Path) -> bool {
        let normalized = shell::shell_path(folder);
        self.folders.contains(folder)
            || self.folders.contains(&normalized)
            || self.invalidates(folder)
    }

    fn invalidates(&self, folder: &Path) -> bool {
        !self.subtrees.is_empty() && {
            let folder = shell::shell_path(folder);
            self.subtrees.iter().any(|root| folder.starts_with(root))
        }
    }

    fn affects_search(&self, root: &Path) -> bool {
        let root = shell::shell_path(root);
        self.folders
            .iter()
            .any(|folder| shell::shell_path(folder).starts_with(&root))
            || self
                .subtrees
                .iter()
                .any(|path| path.starts_with(&root) || root.starts_with(path))
    }

    // Keep the request spelling for reads in flight and the resolved spelling
    // for panes whose listing was already canonicalized.
    fn resolve_folders(&mut self) {
        Self::resolve_paths(&mut self.folders);
    }

    fn resolve_paths(paths: &mut HashSet<PathBuf>) {
        let resolved: Vec<_> = paths
            .iter()
            .filter_map(|folder| std::fs::canonicalize(folder).ok())
            .collect();
        *paths = paths
            .drain()
            .chain(resolved)
            .map(|folder| shell::shell_path(&folder))
            .collect();
    }
}

#[derive(Default)]
struct PasteOutcome {
    moved: bool,
    aborted: bool,
    /// The copy engine left items out (an error skipped in its dialog).
    missed: bool,
    skipped: bool,
    cancelled: bool,
    /// Folders left out because the destination was the folder itself or inside it.
    inside: usize,
    /// Replaced folders left under a temporary name (see `shell::transfer`).
    kept: Vec<PathBuf>,
}
type AnswerTx = mpsc::SyncSender<(paste::Answer, bool)>;
/// Paste worker: read the clipboard, plan (asking the UI about each conflict), then run.
fn paste_job(p: usize, dir: PathBuf) {
    let destinations = shell::PasteDestinations::new(&dir);
    let mut changes = ChangedFolders::default();
    let ole = shell::Apartment::new();
    let result = ole
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|_| run_paste(p, &dir, &destinations, &mut changes));
    post(Reply::paste(p, dir, destinations.take(), changes, result));
}
fn run_paste(
    p: usize,
    dir: &Path,
    destinations: &shell::PasteDestinations,
    changes: &mut ChangedFolders,
) -> Result<PasteOutcome, String> {
    let clip = shell::read_clip()?;
    let moved = clip.moved;
    let done = |(aborted, missed)| PasteOutcome {
        moved,
        aborted,
        missed,
        ..Default::default()
    };
    if clip.paths.is_none() {
        // Shell items without paths: the Windows copy engine resolves conflicts itself.
        return shell::paste_shell_items(dir, &clip, destinations, changes).map(done);
    }
    let paths = clip.paths.unwrap();
    let mut ids = pathid::Idents::default();
    let same_folder = !paths.is_empty()
        && paths.iter().all(|path| {
            path.parent()
                .is_some_and(|d| ids.same(d, dir) == Some(true))
        });
    if same_folder {
        if moved {
            return Err("切り取った項目は既にこのフォルダにあります".into());
        }
        return shell::duplicate(&paths, dir, destinations, changes).map(done);
    }
    // Blocks this worker until the user answers; a closed window counts as Cancel.
    let mut ask = |question: paste::Question| {
        let (tx, rx) = mpsc::sync_channel(1);
        if !post(Reply::Ask(p, question, tx)) {
            return (paste::Answer::Cancel, false);
        }
        rx.recv().unwrap_or((paste::Answer::Cancel, false))
    };
    let Some(plan) = paste::plan(&paths, dir, moved, &mut ask)? else {
        let cancelled = PasteOutcome {
            moved,
            cancelled: true,
            ..Default::default()
        };
        return Ok(cancelled);
    };
    let transferred = shell::transfer(&plan, Some(destinations), changes);
    if !changes.folders.is_empty() {
        // Refresh the paste destination even for a nested merge, for selection and comparison.
        changes.include(dir);
        changes.resolve_folders();
    }
    let shell::Transferred {
        aborted,
        missed,
        kept,
    } = transferred?;
    if moved && !aborted {
        for folder in plan.remove_emptied() {
            changes.include_parent(folder);
        }
        changes.resolve_folders();
        if !plan.skipped && !missed {
            shell::finish_cut(clip.sequence, &paths);
        }
    }
    Ok(PasteOutcome {
        moved,
        aborted,
        missed,
        skipped: plan.skipped,
        cancelled: false,
        inside: plan.inside,
        kept,
    })
}

/// The development sandbox folder, if running from the crate.
fn sandbox_dir() -> Option<PathBuf> {
    app_dir().map(|app| app.join("data").join("sandbox"))
}
/// The crate folder (`app`) when running from `app\target\<profile>`.
fn app_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .find(|dir| dir.join("Cargo.toml").is_file() && dir.join("src").is_dir())
        .map(Path::to_path_buf)
}
/// Settings: `app\data\config.json` while developing (smoke runs use their own copy),
/// otherwise `config.json` next to the exe (portable: the unzipped folder).
fn config_file(smoke_root: Option<&Path>) -> PathBuf {
    if let Some(root) = smoke_root {
        return root.join("config.json");
    }
    if let Some(app) = app_dir() {
        return app.join("data").join("config.json");
    }
    let exe = std::env::current_exe().unwrap_or_default();
    exe.with_file_name("config.json")
}
/// Default start folders while in development: `app\data\sandbox` next to the crate
/// (the exe lives in `app\target\<profile>`), never a system or user folder.
/// Created with a few sample files on first use.
fn sandbox() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let app =
        app_dir().ok_or("app フォルダが見つかりません。開くフォルダを引数で指定してください")?;
    let root = app.join("data").join("sandbox");
    if !root.join("left").is_dir() {
        std::fs::create_dir_all(root.join("left").join("フォルダ A"))?;
        std::fs::create_dir_all(root.join("right"))?;
        for (name, text) in [
            ("メモ.txt", "サンプル"),
            ("file 1.txt", "one"),
            ("file 2.txt", "two"),
            ("file 10.txt", "ten"),
        ] {
            std::fs::write(root.join("left").join(name), text)?;
        }
        std::fs::write(root.join("right").join("file 1.txt"), "right side")?;
    }
    let links = root.join("left").join("リンクの例");
    if !links.exists() {
        link_example(&links)?;
    }
    Ok(root)
}
/// Shows what 設定 > その他 (following links) changes: Ctrl+Alt+Shift+F for "資料" in
/// 検索の起点 finds one file without it and two with it; the link back to the start folder
/// is never entered either way.
fn link_example(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let start = dir.join("検索の起点");
    std::fs::create_dir_all(start.join("ふつうのフォルダ"))?;
    std::fs::create_dir_all(dir.join("起点の外"))?;
    std::fs::write(
        start.join("ふつうのフォルダ").join("資料 1.txt"),
        "検索の起点の中",
    )?;
    std::fs::write(
        dir.join("起点の外").join("資料 2.txt"),
        "リンク先（検索の起点の外）",
    )?;
    std::fs::write(
        dir.join("説明.txt"),
        "「検索の起点」を開いて Ctrl+Alt+Shift+F で「資料」を検索する。\r\n\
         ファイル > 設定 > その他 の「ジャンクションとシンボリックリンクの先も検索する」がオフ（既定）: 資料 1.txt だけ（リンクは結果に出るが中に入らない）。\r\n\
         オン: 「起点の外へのリンク」を通って 資料 2.txt も見つかる。\r\n\
         「起点へ戻るリンク」は走査済みの範囲を指すので、どちらでも中に入らない（循環しない）。\r\n",
    )?;
    for (link, target) in [
        ("起点の外へのリンク", dir.join("起点の外")),
        ("起点へ戻るリンク", start.clone()),
    ] {
        // Junctions need no administrator rights, unlike symbolic links. No console flash.
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut mklink = std::process::Command::new("cmd");
        mklink
            .args(["/c", "mklink", "/J"])
            .arg(start.join(link))
            .arg(target)
            .creation_flags(CREATE_NO_WINDOW);
        mklink.output()?;
    }
    Ok(())
}
/// Start folder when none is configured: the sandbox while developing,
/// otherwise the Desktop (left, 0) and Documents (right, 1).
fn default_start(side: usize) -> Result<PathBuf, Box<dyn std::error::Error>> {
    if app_dir().is_some() {
        return Ok(sandbox()?.join(["left", "right"][side]));
    }
    config::known_folder(side).ok_or_else(|| {
        "既定のフォルダが見つかりません。開くフォルダを引数で指定してください".into()
    })
}

/// A panic (on any thread) is appended to `crash.log` beside the settings: released builds
/// have no console, so it would otherwise leave no trace.
fn crash_log(file: PathBuf) {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        use std::io::Write;
        let thread = std::thread::current();
        let entry = format!(
            "[{}] enyFile {} thread '{}': {info}\n{}\n\n",
            jiff::ZonedDateTime::now().strftime("%Y-%m-%d %H:%M:%S"),
            env!("CARGO_PKG_VERSION"),
            thread.name().unwrap_or("?"),
            std::backtrace::Backtrace::force_capture(),
        );
        if let Ok(mut log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file)
        {
            let _ = log.write_all(entry.as_bytes());
        }
        default(info);
    }));
}

const RENDER_PENDING: &str = "描画を再初期化します";

fn rebuild_rendering(
    ui: &App,
    reason: &'static str,
    registration: &RefCell<Option<dnd::Registration>>,
    attached: &Cell<Option<HWND>>,
    activity: &RefCell<recovery::Activity>,
) {
    let started = Instant::now();
    let old = hwnd(ui);
    let position = ui.window().position();
    let size = ui.window().size();
    let maximized = ui.window().is_maximized();
    recovery::checkpoint(format!(
        "render recovery: begin; reason={reason}; hwnd={old:?}; {}",
        activity.borrow().status()
    ));
    ui.invoke_dismiss_menu();
    // Revoke against the old HWND before Windows can reuse its numeric value.
    let old_registration = registration.borrow_mut().take();
    drop(old_registration);
    attached.set(None);
    activity.borrow_mut().begin_rebuild(started);
    let result = ui.hide().and_then(|()| {
        ui.window().set_position(position);
        ui.window().set_size(size);
        ui.window().set_maximized(maximized);
        ui.show()
    });
    recovery::checkpoint(format!(
        "render recovery: hide/show returned; elapsed_ms={} old={old:?} new={:?} result={result:?}",
        started.elapsed().as_millis(),
        hwnd(ui)
    ));
    if let Err(error) = result {
        // A failed re-show must not silently strand the UI hidden.
        let retry = ui.show();
        recovery::checkpoint(format!("render recovery: retry show; result={retry:?}"));
        if retry.is_err() {
            let _ = slint::quit_event_loop();
        }
        ui.set_message(format!("描画の再初期化に失敗しました: {error}").into());
        ui.set_message_error(true);
    } else {
        // Recovery can wait behind file operations. Preserve any later notification.
        if ui.get_message() == RENDER_PENDING && !ui.get_message_error() {
            ui.set_message("描画を再初期化しました".into());
        }
        ui.window().request_redraw();
    }
}

fn numpad_layout(
    key: slint::winit_030::winit::keyboard::PhysicalKey,
    state: impl Fn(windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY) -> i16,
) -> Option<usize> {
    use slint::winit_030::winit::keyboard::{KeyCode, PhysicalKey};
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    let (count, navigation) = match key {
        PhysicalKey::Code(KeyCode::Numpad2) => (2, VK_DOWN),
        PhysicalKey::Code(KeyCode::Numpad3) => (3, VK_NEXT),
        PhysicalKey::Code(KeyCode::Numpad4) => (4, VK_LEFT),
        _ => return None,
    };
    // With NumLock on, Windows can synthesize Shift-up before the navigation key.
    let shift = state(VK_SHIFT) < 0 || (state(VK_NUMLOCK) & 1 != 0 && state(navigation) < 0);
    (shift && state(VK_CONTROL) < 0 && state(VK_MENU) >= 0).then_some(count)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Must be set before any worker threads start. On Windows ordinary hide/show
    // retains the GL context; this Slint 1.18.1 switch forces suspend/recreation.
    // SAFETY: On Windows the standard library supports concurrent environment reads and writes.
    unsafe {
        std::env::set_var("SLINT_DESTROY_WINDOW_ON_HIDE", "1");
    }
    // First, before anything loads a DLL by name (the graphics stack, the Shell).
    shell::harden_dll_search();
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let smoke = args.iter().position(|a| a.as_os_str() == "--smoke");
    let network_smoke = args.iter().position(|a| a.as_os_str() == "--network-smoke");
    let render_smoke = args
        .iter()
        .position(|a| a.as_os_str() == "--render-recovery-smoke");
    if let Some(i) = render_smoke {
        let root = args
            .get(i + 1)
            .ok_or("--render-recovery-smoke <test-root>")?;
        std::fs::create_dir_all(root.join("left"))?;
        std::fs::create_dir_all(root.join("right"))?;
    }
    if let Some(i) = network_smoke
        && args.get(i + 2).is_none()
    {
        return Err("--network-smoke <local-test-root> <remote-test-folder>".into());
    }
    // `--demo <root> <frames>`: records the README animation (demo.rs) in a fresh `<root>`.
    let demo = args.iter().position(|a| a.as_os_str() == "--demo");
    if let Some(i) = demo {
        let root = args.get(i + 1).ok_or("--demo <root> <frames>")?;
        demo::prepare(root)?;
    }
    let own_root = smoke
        .or(demo)
        .or(network_smoke)
        .or(render_smoke)
        .map(|i| args[i + 1].as_path());
    crash_log(config_file(own_root).with_file_name("crash.log"));
    let config = config::Config::load(config_file(own_root));
    let (left, right) = match smoke {
        Some(i) => {
            let root = args.get(i + 1).ok_or("--smoke <root> <log>")?;
            (root.join("left"), root.join("right"))
        }
        None if network_smoke.is_some() => {
            let i = network_smoke.unwrap();
            (args[i + 1].join("local"), args[i + 2].clone())
        }
        None if demo.is_some() => demo::start_folders(own_root.unwrap()),
        None if render_smoke.is_some() => (
            own_root.unwrap().join("left"),
            own_root.unwrap().join("right"),
        ),
        // No arguments: the configured start folders, else the development sandbox.
        None if args.is_empty() => {
            // Developing: the sandbox (and its samples) is there even with start folders set.
            if app_dir().is_some() {
                let _ = sandbox();
            }
            let [start_left, start_right] = config.start.clone();
            let left = match start_left {
                Some(p) => p,
                None => default_start(0)?,
            };
            let right = match start_right {
                Some(p) => p,
                None => default_start(1)?,
            };
            (left, right)
        }
        None => (args[0].clone(), args.get(1).unwrap_or(&args[0]).clone()),
    };
    let _ole = shell::Apartment::new()?;
    let ui = App::new()?;
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    let panes = std::array::from_fn(|p| Pane {
        model: Rc::new(RowsModel {
            clipboard: Default::default(),
            compare: RefCell::new(None),
            duplicates: RefCell::new(None),
            data: RefCell::new(Arc::new(Snapshot::default())),
            selection: RefCell::new(Selection::default()),
            special: Default::default(),
            page_start: Cell::new(0),
            page_size: Cell::new(30),
            ext_colors: Default::default(),
            drives: RefCell::new(Arc::new(Vec::new())),
            notify: ModelNotify::default(),
            file_images: Default::default(),
        }),
        worker: Worker::new(p),
        retiring_worker: None,
        listing_progress: Arc::new(Mutex::new(Instant::now())),
        generation: 0,
        navigation: 0,
        pending: None,
        pending_path: PathBuf::new(),
        pending_order: (0, false),
        stale: false,
        watch: None,
        busy: slint::Timer::default(),
        deadline: slint::Timer::default(),
        wsl_paused: false,
        back: Vec::new(),
        forward: Vec::new(),
        column: 0,
        descending: false,
        prefix: String::new(),
        fallback: None,
        typed: Instant::now(),
        filter: None,
        pending_filter: None,
        finder: None,
        search_workers: Default::default(),
        found: None,
        painted: Cell::new(None),
    });
    ui.set_p0_rows(ModelRc::from(panes[0].model.clone()));
    ui.set_p1_rows(ModelRc::from(panes[1].model.clone()));
    ui.set_p2_rows(ModelRc::from(panes[2].model.clone()));
    ui.set_p3_rows(ModelRc::from(panes[3].model.clone()));
    let controller = Rc::new(RefCell::new(Controller {
        clipboard_reader: clipmark::reader(),
        clipboard_sequence: None,
        ui: ui.as_weak(),
        panes,
        active: 1,
        operations: 0,
        confirming: 0,
        render_rebuild: Default::default(),
        asking: VecDeque::new(),
        config,
        settings: Default::default(),
        settings_colors: Vec::new(),
        settings_ext: Vec::new(),
        settings_font: (String::new(), 0.0),
        settings_agent_folders: Vec::new(),
        bookmark_draft: Vec::new(),
        next_bookmark_row: 0,
        bookmark_picks: Default::default(),
        settings_picks: Default::default(),
        agent: Agent::new(),
        drives: Arc::new(Vec::new()),
        menus: ctxmenu::Menus::start(|outcome| {
            post(Reply::Menu(outcome));
        }),
        naming: None,
        finding: None,
        search: String::new(),
        tree_search: String::new(),
        searches: 0,
        typing: slint::Timer::default(),
        index_limit: finder::INDEX_LIMIT,
        drag_probe: None,
        drive_cursors: HashMap::new(),
        compare: None,
        compare_workers: compare_view::FolderWorkers::default(),
        duplicate_workers: Default::default(),
        previous: 0,
        demo: demo.is_some(),
        props: None,
        props_opened: 0,
        props_workers: props::PropsWorkers::default(),
    }));
    CONTROLLER.with(|c| *c.borrow_mut() = Some(controller.clone()));
    callbacks::register_navigation_and_settings(&ui, &controller);
    controller.borrow().sync_bookmarks();
    {
        let config = &controller.borrow().config;
        ui.set_split(config.split);
        ui.set_col_a(config.split3_columns[0]);
        ui.set_col_b(config.split3_columns[1]);
        ui.set_row_a(config.split3_rows[0]);
        ui.set_row_b(config.split3_rows[1]);
        ui.set_quad_x(config.split4[0]);
        ui.set_quad_y(config.split4[1]);
        ui.set_agent_split(config.agent_split);
        ui.set_agent_enabled(config.agent_enabled);
    }
    callbacks::register_appearance(&ui, &controller);
    let activity = Rc::new(RefCell::new(recovery::Activity::default()));
    {
        let rendering_activity = activity.clone();
        match ui.window().set_rendering_notifier(move |state, _| {
            match state {
                slint::RenderingState::BeforeRendering => {
                    rendering_activity.borrow_mut().rendering_started()
                }
                // This is before swap/presentation, not proof that pixels reached the screen.
                slint::RenderingState::AfterRendering => {
                    rendering_activity.borrow_mut().frame();
                    if smoke.is_some() {
                        dnd::smoke_frame_rendered();
                    }
                }
                slint::RenderingState::RenderingSetup
                | slint::RenderingState::RenderingTeardown => {
                    if matches!(state, slint::RenderingState::RenderingSetup) {
                        rendering_activity.borrow_mut().rendering_setup();
                    }
                    recovery::record(format!("rendering lifecycle: {state:?}"));
                }
                _ => {}
            }
        }) {
            Ok(()) => activity.borrow_mut().observe_rendering(),
            Err(error) => recovery::record(format!(
                "rendering notifier unavailable: {error}; observing redraw events only"
            )),
        }
    }
    {
        use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
        let c = Rc::downgrade(&controller);
        let activity = activity.clone();
        let weak = ui.as_weak();
        ui.window().on_winit_window_event(move |_, event| {
            if matches!(
                event,
                winit::event::WindowEvent::Focused(_) | winit::event::WindowEvent::Occluded(_)
            ) {
                recovery::record(format!(
                    "native window state: {event:?}; {}",
                    activity.borrow().status()
                ));
            }
            match event {
                winit::event::WindowEvent::RedrawRequested => activity.borrow_mut().redraw_event(),
                winit::event::WindowEvent::MouseInput { .. }
                | winit::event::WindowEvent::MouseWheel { .. }
                | winit::event::WindowEvent::KeyboardInput { .. } => {
                    activity.borrow_mut().input(Instant::now())
                }
                _ => {}
            }
            if let winit::event::WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } = event
                && event.state.is_pressed()
                && let Some(count) = numpad_layout(event.physical_key, |key| {
                    // SAFETY: GetKeyState reads the calling UI thread's keyboard state.
                    unsafe {
                        windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(key.0.into())
                    }
                })
                && weak.upgrade().is_some_and(|ui| ui.get_listing_focused())
                && let Some(c) = c.upgrade()
            {
                let mut c = c.borrow_mut();
                if !event.repeat && c.confirming == 0 {
                    c.layout_shortcut(count);
                }
                return EventResult::PreventDefault;
            }
            if matches!(event, winit::event::WindowEvent::Focused(true)) {
                if let Some(ui) = weak.upgrade() {
                    ui.window()
                        .with_winit_window(|window| window.request_redraw());
                }
                let c = c.clone();
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Some(c) = c.upgrade() {
                        c.borrow_mut().refresh_visible(None, true);
                    }
                });
            }
            EventResult::Propagate
        });
    }
    callbacks::register_file_actions(&ui, &controller);
    // Drive list: refreshed in the background (labels and free space), sent only on change.
    std::thread::spawn(|| {
        let _com = shell::Apartment::new();
        let mut last = Vec::new();
        loop {
            let drives = listing::drives();
            if drives != last {
                last = drives.clone();
                if !post(Reply::Drives(Arc::new(drives))) {
                    return;
                }
            }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
    callbacks::register_input_and_close(&ui, &controller);
    // Set before show, so the window opens in place instead of jumping there.
    if demo.is_some() {
        ui.window().set_size(demo::SIZE);
    } else if let Some(w) = controller
        .borrow()
        .config
        .window
        .filter(|w| shell::on_screen(w.x, w.y, w.width))
    {
        ui.window()
            .set_position(slint::PhysicalPosition::new(w.x, w.y));
        ui.window()
            .set_size(slint::PhysicalSize::new(w.width, w.height));
        ui.window().set_maximized(w.maximized);
    }
    ui.show()?;
    // winit creates the native window once the event loop runs; poll briefly for its HWND.
    let revoke = Rc::new(slint::Timer::default());
    let drop_registration = Rc::new(RefCell::new(None));
    let attached_window = Rc::new(Cell::new(None));
    {
        let weak = ui.as_weak();
        let registration = drop_registration.clone();
        let attached = attached_window.clone();
        let stop = Rc::downgrade(&revoke);
        revoke.start(slint::TimerMode::Repeated, Duration::from_millis(50), move || {
            let handle = weak.upgrade().and_then(|ui| hwnd(&ui));
            if handle == attached.get() { return; }
            let old_registration = registration.borrow_mut().take();
            drop(old_registration);
            attached.set(None);
            if let Some(h) = handle {
                shell::revoke_drop_target(h);
                match dnd::register(h, weak.clone()) {
                    Ok(target) => *registration.borrow_mut() = Some(target),
                    Err(e) => { if let Some(ui) = weak.upgrade() { ui.set_message(format!("ドロップ受付を登録できません: {e}").into()); ui.set_message_error(true); } }
                }
                shell::dark_title_bar(h);
                shell::window_icon(h);
                let weak = weak.clone();
                shell::hook_window(h, Box::new(move |notice| {
                    match notice {
                        shell::WindowNotice::FrameClick => {
                            if let Some(ui) = weak.upgrade() {
                                ui.invoke_dismiss_menu();
                            }
                        }
                        shell::WindowNotice::Resumed => { post(Reply::Resumed); }
                        shell::WindowNotice::DisplayOn => { post(Reply::RecoverRendering("session display on")); }
                        shell::WindowNotice::SessionEnding => end_session(),
                        shell::WindowNotice::DragWheel(wparam, lparam) => {
                            if let Some(ui) = weak.upgrade() { dnd::wheel(&ui, h, wparam, lparam); }
                        }
                        shell::WindowNotice::DragTask => dnd::run_deferred(),
                        shell::WindowNotice::DragRedraw => dnd::redraw(h),
                    }
                }));
                if let Some(c) = CONTROLLER.with(|c| c.borrow().clone()) {
                    c.borrow().apply_opacity();
                }
                attached.set(Some(h));
                recovery::record(format!("native window initialized: hwnd={h:?}; drop target, power notifications and opacity reapplied"));
                if let Some(timer) = stop.upgrade() { timer.stop(); }
            }
        });
    }
    {
        let mut c = controller.borrow_mut();
        // Panes 3 and 4 (3/4-pane layouts) start where the left and right ones do.
        c.navigate(0, left.clone(), Mode::New(None));
        c.navigate(1, right.clone(), Mode::New(None));
        c.navigate(2, left, Mode::New(None));
        c.navigate(3, right, Mode::New(None));
        let ui = c.ui.upgrade().unwrap();
        ui.set_pane_count(c.config.panes as i32);
        ui.set_three_columns(c.config.three_columns);
        ui.set_active_pane(1);
        ui.set_active_hidden(c.config.show_hidden[1]);
        c.sync_columns();
        if let Some(notice) = c.config.notice.take() {
            c.message(notice);
        }
        // The memory is there from the start (the release zip ships it; this covers the
        // development build and folders from older versions). Off the UI thread.
        let memory = c.config.agent_memory();
        let known = c.config.agent_memory_approved.is_some();
        c.agent.reading_baseline = !known;
        std::thread::spawn(move || {
            // Before this check existed the file was trusted as it was: so it is, once.
            match agent::read_memory(&memory) {
                Ok(text) if !known => {
                    post(Reply::MemoryBaseline(Ok(text)));
                }
                Ok(_) => {}
                Err(e) => {
                    post(Reply::MemoryBaseline(Err(format!(
                        "メモリファイルを確認できません: {e}"
                    ))));
                }
            }
        });
    }
    // The right pane starts active.
    ui.invoke_focus_pane(1);
    let _recovery = recovery::start(config_file(own_root).with_file_name("recovery.log"));
    let heartbeat = slint::Timer::default();
    {
        let c = Rc::downgrade(&controller);
        let registration = drop_registration.clone();
        let attached = attached_window.clone();
        let activity = activity.clone();
        let native_init = revoke.clone();
        heartbeat.start(slint::TimerMode::Repeated, Duration::from_secs(1), move || {
            if SESSION_ENDING.get() { return; }
            if let Some(c) = c.upgrade() {
                let Ok(mut controller) = c.try_borrow_mut() else { return };
                let c = &mut *controller;
                c.start_waiting_search_workers();
                c.props_workers.start_waiting();
                c.sync_clipboard_marks();
                if activity.borrow_mut().retry_redraw(Instant::now()) {
                    if let Some(ui) = c.ui.upgrade() {
                        use slint::winit_030::WinitWindowAccessor;
                        ui.window().with_winit_window(|window| window.request_redraw());
                        recovery::record(format!("input without observed render for 2s; requesting native redraw; {}", activity.borrow().status()));
                    }
                    if activity.borrow().rebuild_needed() {
                        c.render_rebuild.request("render watchdog");
                    }
                }
                let panes: Vec<_> = c.panes.iter().enumerate().map(|(p, pane)| {
                    format!("pane={} pending={} folder={}", p + 1, pane.pending.is_some(), shown(&pane.model.data.borrow().dir))
                }).collect();
                recovery::heartbeat(format!("active={} operations={} confirming={}; {}; {}", c.active + 1, c.operations, c.confirming, activity.borrow().status(), panes.join("; ")));
                let ui = c.ui.upgrade();
                let safe = c.operations == 0 && c.confirming == 0
                    && ui.as_ref().is_some_and(|ui| ui.window().is_visible() && !ui.window().is_minimized())
                    && !dnd::is_dragging();
                let reason = c.render_rebuild.take_ready(Instant::now(), safe);
                drop(controller);
                if let (Some(reason), Some(ui)) = (reason, ui) {
                    rebuild_rendering(&ui, reason, &registration, &attached, &activity);
                    native_init.restart();
                }
            }
        });
    }
    let _smoke = smoke.map(|i| {
        smoke::start(
            controller.clone(),
            args[i + 1].clone(),
            args.get(i + 2).cloned(),
        )
    });
    let _network_smoke = network_smoke.map(|i| {
        network_smoke::start(controller.clone(), args[i + 1].clone(), args[i + 2].clone())
    });
    let _demo = demo.map(|i| {
        demo::start(
            controller.clone(),
            args[i + 1].clone(),
            args.get(i + 2).cloned(),
        )
    });
    let _render_check = render_smoke.map(|i| {
        rendercheck::start(
            controller.clone(),
            activity.clone(),
            attached_window.clone(),
            args[i + 1].clone(),
        )
    });
    // hide/show recovery temporarily leaves no native window. Only a real close
    // request (above) or session shutdown should terminate the application.
    slint::run_event_loop_until_quit()?;
    recovery::checkpoint(format!(
        "UI event loop exited; Windows session ending={}",
        SESSION_ENDING.get()
    ));
    CONTROLLER.with(|c| c.borrow_mut().take());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numpad_layout_requires_ctrl_shift_and_a_physical_numpad_key() {
        use slint::winit_030::winit::keyboard::KeyCode;
        use windows::Win32::UI::Input::KeyboardAndMouse::*;
        for (digit, dedicated, nav, count) in [
            (KeyCode::Numpad2, KeyCode::ArrowDown, VK_DOWN, 2),
            (KeyCode::Numpad3, KeyCode::PageDown, VK_NEXT, 3),
            (KeyCode::Numpad4, KeyCode::ArrowLeft, VK_LEFT, 4),
        ] {
            let check = |code: KeyCode, held: &[VIRTUAL_KEY], locked: bool| {
                numpad_layout(code.into(), |key| {
                    if key == VK_NUMLOCK {
                        i16::from(locked)
                    } else if held.contains(&key) {
                        i16::MIN
                    } else {
                        0
                    }
                })
            };
            assert_eq!(check(digit, &[VK_CONTROL, VK_SHIFT], false), Some(count));
            assert_eq!(check(digit, &[VK_CONTROL, nav], true), Some(count));
            assert_eq!(check(digit, &[VK_CONTROL, nav], false), None);
            assert_eq!(check(digit, &[VK_CONTROL], true), None);
            assert_eq!(check(digit, &[VK_SHIFT], false), None);
            assert_eq!(check(digit, &[VK_CONTROL, VK_SHIFT, VK_MENU], true), None);
            assert_eq!(check(dedicated, &[VK_CONTROL, VK_SHIFT], false), None);
        }
    }

    #[test]
    fn navigation_discards_unstarted_icons_from_the_previous_listing() {
        let wait = Duration::from_secs(10);
        let (reply_tx, replies) = mpsc::channel();
        let (loaded_tx, loaded) = mpsc::channel();
        let (finish_old, old_loading) = mpsc::channel();
        let (publish_listing, listing_waiting) = mpsc::channel();
        let first = icons::type_key("old-first", false);
        let first_to_load = Mutex::new(Some(first.clone()));
        let worker = Worker::with_icon_loader(
            0,
            move |reply| {
                let listing = matches!(reply, Reply::Listing(..));
                if reply_tx.send(reply).is_err() {
                    return false;
                }
                !listing || listing_waiting.recv_timeout(wait).is_ok()
            },
            move |key| {
                loaded_tx.send(key.clone()).unwrap();
                let mut first = first_to_load.lock().unwrap();
                if first.as_ref() == Some(key) {
                    *first = None;
                    old_loading.recv_timeout(wait).unwrap();
                }
                true
            },
        );

        let old = icons::type_key("old-remaining", false);
        let current = icons::type_key("current", false);
        worker.request_icons(1, vec![first.clone(), old.clone()]);
        assert_eq!(loaded.recv_timeout(wait).unwrap(), first);

        worker.submit(Job {
            progress: Arc::new(Mutex::new(Instant::now())),
            generation: 2,
            path: PathBuf::new(),
            source: Some(Arc::new(Snapshot::default())),
            column: 0,
            descending: false,
            show_hidden: false,
            filter: None,
            automatic: false,
        });
        finish_old.send(()).unwrap();
        assert!(matches!(replies.recv_timeout(wait), Ok(Reply::Icons(0, 1))));
        assert!(matches!(
            replies.recv_timeout(wait),
            Ok(Reply::Listing(0, 2, Ok(_)))
        ));

        // The other pane can still request the same key from its unchanged listing.
        let (other_tx, other_loaded) = mpsc::channel();
        let other =
            Worker::with_icon_loader(1, |_| true, move |key| other_tx.send(key.clone()).is_ok());
        other.request_icons(1, vec![old.clone()]);

        // The worker took the listing job, but the UI has not applied its reply yet.
        worker.request_icons(1, vec![old.clone()]);
        assert!(worker.mail.0.lock().unwrap().icons.is_empty());
        worker.request_icons(2, vec![current.clone()]);
        publish_listing.send(()).unwrap();
        assert_eq!(loaded.recv_timeout(wait).unwrap(), current);
        assert!(matches!(replies.recv_timeout(wait), Ok(Reply::Icons(0, 2))));
        assert_eq!(other_loaded.recv_timeout(wait).unwrap(), old);
    }

    #[test]
    fn listing_worker_recovers_with_at_most_one_retiring_worker() {
        let path = std::env::current_dir().unwrap();
        let submit = |worker: &Worker, generation, path: &Path| {
            worker.submit(Job {
                progress: Arc::new(Mutex::new(Instant::now())),
                generation,
                path: path.to_owned(),
                source: None,
                column: 0,
                descending: false,
                show_hidden: false,
                filter: None,
                automatic: false,
            });
        };
        let blocked_worker = || {
            let (tx, replies) = mpsc::channel();
            let (unblock, blocked) = mpsc::channel::<()>();
            let worker = Worker::with_replies(0, move |reply| {
                if matches!(reply, Reply::Listing(..)) {
                    let _ = tx.send(reply);
                    let _ = blocked.recv();
                }
                true
            });
            (worker, replies, unblock)
        };
        let expect_listing =
            |replies: &mpsc::Receiver<Reply>, generation, path: &Path| match replies
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
            {
                Reply::Listing(0, id, Ok(snapshot)) => {
                    assert_eq!(id, generation);
                    assert_eq!(snapshot.dir, std::fs::canonicalize(path).unwrap());
                }
                _ => panic!("expected a successful local listing"),
            };

        let (mut worker, old_replies, unblock_old) = blocked_worker();
        let mut retiring = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while worker.mail.0.lock().unwrap().working {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(worker.recover(&mut retiring, || panic!("idle worker can be reused")));
        submit(&worker, 1, &path);
        expect_listing(&old_replies, 1, &path);

        let (replacement, replies, unblock_replacement) = blocked_worker();
        assert!(worker.recover(&mut retiring, || replacement));
        let other = path.parent().unwrap();
        submit(&worker, 3, other);
        expect_listing(&replies, 3, other);
        assert!(!worker.recover(&mut retiring, || panic!("retiring slot is occupied")));

        drop(unblock_old);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !retiring.as_ref().unwrap().thread.is_finished() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(worker.recover(&mut retiring, || Worker::new(0)));
        drop(unblock_replacement);
    }

    #[test]
    fn listing_worker_keeps_incomplete_on_filter_and_clears_it_on_reload() {
        let path = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = Worker::with_replies(0, move |reply| {
            !matches!(reply, Reply::Listing(..)) || tx.send(reply).is_ok()
        });
        let mut snapshot = Snapshot::new(path.clone(), Vec::new(), None);
        snapshot.incomplete = true;
        for (generation, source, filter, incomplete) in [
            (
                1,
                Some(Arc::new(snapshot)),
                listing::Pattern::new("*.rs"),
                true,
            ),
            (2, None, None, false),
        ] {
            worker.submit(Job {
                progress: Arc::new(Mutex::new(Instant::now())),
                generation,
                path: path.clone(),
                source,
                column: 0,
                descending: false,
                show_hidden: false,
                filter,
                automatic: false,
            });
            let Reply::Listing(0, id, Ok(snapshot)) =
                rx.recv_timeout(Duration::from_secs(10)).unwrap()
            else {
                panic!("expected a successful listing");
            };
            assert_eq!(id, generation);
            assert_eq!(snapshot.incomplete, incomplete);
        }
    }

    #[test]
    fn typing_search_ignores_special_keys() {
        use slint::platform::Key;

        for key in [Key::LeftArrow, Key::RightArrow, Key::Shift, Key::F12] {
            assert!(!is_key_text(&slint::SharedString::from(key)));
        }
        assert!(!is_key_text(""));
        assert!(!is_key_text("a\u{f702}"));
        assert!(is_key_text("資料 A"));
    }

    /// The sandbox's link example shows what following links changes in a search.
    #[test]
    fn link_example_search() {
        let dir = std::env::temp_dir().join(format!("enyfile-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        link_example(&dir).unwrap();
        let start = dir.join("検索の起点");
        for (follow, expected) in [
            (false, vec!["資料 1.txt"]),
            (true, vec!["資料 1.txt", "資料 2.txt"]),
        ] {
            let (tx, rx) = mpsc::channel();
            let (finder, _) = finder::Finder::start(
                start.clone(),
                false,
                follow,
                finder::INDEX_LIMIT,
                move |event| tx.send(event).is_ok(),
            );
            finder.query(1, listing::Pattern::new("資料").unwrap());
            let mut found = Vec::new();
            loop {
                if let finder::Event::Found(1, batch, done) =
                    rx.recv_timeout(Duration::from_secs(10)).unwrap()
                {
                    found.extend(batch.into_iter().map(|e| e.name.to_string()));
                    if done.is_some() {
                        break;
                    }
                }
            }
            found.sort();
            assert_eq!(found, expected, "follow: {follow}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
