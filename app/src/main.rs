#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod agent;
mod clipmark;
mod compare;
mod config;
mod ctxmenu;
mod demo;
mod dnd;
mod finder;
mod icons;
mod listing;
mod network_smoke;
mod paste;
mod pathid;
mod pathinput;
mod props;
mod recovery;
mod rendercheck;
mod rows;
mod settings;
mod shell;
mod smoke;
mod theme;
use listing::{Drive, Entry, Selection};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use rows::{Positions, RowsModel, Slot, Snapshot, Special};
use slint::{ComponentHandle, Model, ModelNotify, ModelRc};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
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
    /// Background refresh: never start a stopped WSL distribution.
    Automatic,
    /// Refresh and move the cursor to exactly the created or renamed item.
    Made(Arc<PathBuf>),
    Sort,
    /// Refresh after paste: select the pasted items (and anything new), like Explorer.
    Pasted(Positions, Arc<Vec<PathBuf>>),
    /// Back from search results to the folder as it was.
    Return(Saved),
}
struct Job {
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
    /// Lower-cased names already in the folder (the renamed item itself excluded).
    taken: HashSet<String>,
    before: Positions,
}
enum Reply {
    /// Per-file icons (exe, lnk, ...) of the listing in this pane are ready.
    Icons(usize),
    Drives(Arc<Vec<Drive>>),
    Menu(ctxmenu::Outcome),
    /// Rename or creation done: (pane, folder, listing before, result path).
    Made(usize, PathBuf, Positions, Result<PathBuf, String>),
    Listing(usize, u64, Result<Arc<Snapshot>, String>),
    AutomaticSkipped(usize, u64, String),
    Changed(usize, PathBuf),
    ClipboardFiles(u32, Arc<clipmark::Files>),
    Resumed,
    RecoverRendering(&'static str),
    Pasted(
        usize,
        PathBuf,
        Positions,
        Vec<PathBuf>,
        Result<PasteOutcome, String>,
    ),
    Ask(usize, paste::Question, AnswerTx),
    /// A delete's confirmation was answered yes (or there was none).
    Deleting,
    /// Whether `Deleting` came first.
    Deleted(Result<bool, String>, bool),
    Opened(Result<(), String>),
    /// A `shell:` name typed in pane `usize`: its folder, or None when Explorer showed it.
    ShellFolder(usize, u64, Result<Option<PathBuf>, String>),
    /// Folder chosen in the settings dialog for place `usize`.
    Picked(usize, PathBuf),
    /// From the recursive search walk `u64` of a pane.
    Finder(usize, u64, finder::Event),
    /// From agent run `u64` (Ctrl+I).
    Agent(u64, agent::Event),
    /// The settings dialog's hint for an empty agent program field.
    AgentFound(String),
    AgentVersion(Result<String, String>),
    /// The memory file at startup, accepted as it is when no accepted text is known yet.
    MemoryBaseline(String),
    /// 元に戻す wrote the accepted memory back.
    MemoryRestored(Result<(), String>),
    /// The properties dialog `u64` (Alt+Enter): the item read, then its SHA-256.
    Props(u64, Result<props::Info, String>),
    /// The item is slow to read: show the dialog without its details.
    PropsShow(u64),
    Hash(u64, props::Hashing),
    Usage(u64, props::Measuring),
}
/// `Reply::Picked` for 設定 > エージェント's folder list rather than a place.
const AGENT_FOLDER: usize = 100;
/// `Reply::Picked` for row `i - BOOKMARK_FOLDER` of the bookmark editor.
const BOOKMARK_FOLDER: usize = 200;
/// Ctrl+I: the conversation with the agent CLI.
struct Agent {
    /// The next request continues it; 新しい会話 forgets it.
    session: Option<String>,
    run: Option<agent::Run>,
    /// Events from runs left behind by 新しい会話 are ignored.
    id: u64,
    lines: Rc<slint::VecModel<AgentLine>>,
    started: Instant,
    status: String,
    /// Requests sent this session, for ↑ / ↓ in the input; `recall` is the one shown and
    /// `draft` what was typed before going back.
    history: Vec<String>,
    recall: Option<usize>,
    draft: String,
    /// The CLI's version (Err: not found), asked when the panel first opens.
    version: Option<Result<String, String>>,
    version_asked: bool,
    /// Ticks the elapsed seconds in the panel header while a run goes on.
    clock: slint::Timer,
    /// The memory file's changed text the dialog asks about.
    memory: Option<String>,
}
/// The panel keeps this many log lines, and ↑ goes back this many requests.
const AGENT_LINES: usize = 1000;
// Keep long individual replies, but do not retain 1000 maximum-sized JSON records.
const AGENT_LOG_BYTES: usize = 16 * 1024 * 1024;
const AGENT_HISTORY: usize = 100;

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

struct Mail {
    pending: Option<Job>,
    closed: bool,
}
/// One listing/sort worker per pane. A newer request replaces an unstarted older one.
struct Worker {
    mail: Arc<(Mutex<Mail>, Condvar)>,
    thread: std::thread::JoinHandle<()>,
}
impl Worker {
    fn new(pane: usize) -> Self {
        let mail = Arc::new((
            Mutex::new(Mail {
                pending: None,
                closed: false,
            }),
            Condvar::new(),
        ));
        let worker = mail.clone();
        let thread = std::thread::spawn(move || {
            // File type names come from the Shell, which needs COM on this thread.
            let _com = shell::Apartment::new();
            loop {
                let job = {
                    let (lock, cv) = &*worker;
                    let mut m = lock.lock().unwrap();
                    while m.pending.is_none() && !m.closed {
                        m = cv.wait(m).unwrap();
                    }
                    if m.closed {
                        return;
                    }
                    m.pending.take().unwrap()
                };
                let fresh = job.source.is_none();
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
                let result = if let Some(source) = job.source {
                    let rows = source
                        .unfiltered
                        .as_ref()
                        .map_or_else(|| source.rows.clone(), |all| all.as_ref().clone());
                    Ok((source.dir.clone(), rows, source.volume.clone()))
                } else {
                    listing::read(&job.path, job.show_hidden).map(|(dir, rows)| {
                        let volume = listing::volume(&dir).map(Arc::new);
                        (dir, rows, volume)
                    })
                };
                let result = result.map(|(dir, mut rows, volume)| {
                    listing::sort(&mut rows, job.column, job.descending);
                    let Some(filter) = &job.filter else {
                        return Arc::new(Snapshot::new(dir, rows, volume));
                    };
                    let shown = rows
                        .iter()
                        .filter(|e| filter.matches_entry(e))
                        .cloned()
                        .collect();
                    let mut snapshot = Snapshot::new(dir, shown, volume);
                    snapshot.unfiltered = Some(Arc::new(rows));
                    Arc::new(snapshot)
                });
                // Files with their own icon (exe, lnk, ...) are looked up after the list shows.
                let per_file: Vec<(Arc<str>, Arc<PathBuf>)> = match &result {
                    Ok(snapshot) if fresh => snapshot
                        .unfiltered
                        .as_deref()
                        .unwrap_or(&snapshot.rows)
                        .iter()
                        .filter(|e| e.icon != e.type_icon && icons::get(&e.icon).is_none())
                        .map(|e| (e.icon.clone(), e.path.clone()))
                        .collect(),
                    _ => Vec::new(),
                };
                // Kind icons the Shell failed to give (it can be busy): asked again below.
                let mut missing: Vec<(Arc<str>, bool)> = match &result {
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
                if !per_file.is_empty() {
                    for (key, path) in &per_file {
                        // A newer request wins: stop and let it run.
                        if worker.0.lock().unwrap().pending.is_some() {
                            break;
                        }
                        icons::ensure_path(key, &shell::shell_path(path));
                    }
                    if !post(Reply::Icons(pane)) {
                        return;
                    }
                }
                for _ in 0..3 {
                    if missing.is_empty() {
                        break;
                    }
                    // Waits on the mailbox, so a new request is not held up by the retry.
                    let (lock, cv) = &*worker;
                    let waiting = lock.lock().unwrap();
                    let waiting = cv
                        .wait_timeout_while(waiting, icons::RETRY, |m| {
                            m.pending.is_none() && !m.closed
                        })
                        .unwrap()
                        .0;
                    if waiting.pending.is_some() || waiting.closed {
                        break;
                    }
                    drop(waiting);
                    for (key, directory) in &missing {
                        icons::ensure_type(key, *directory);
                    }
                    let before = missing.len();
                    missing.retain(|(key, _)| icons::get(key).is_none());
                    if missing.len() < before && !post(Reply::Icons(pane)) {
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
        self.mail.0.lock().unwrap().pending = None;
        let handle = windows::Win32::Foundation::HANDLE(self.thread.as_raw_handle());
        let _ = unsafe { windows::Win32::System::IO::CancelSynchronousIo(handle) };
    }
    fn submit(&self, job: Job) {
        let (lock, cv) = &*self.mail;
        lock.lock().unwrap().pending = Some(job);
        cv.notify_one();
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let (lock, cv) = &*self.mail;
        lock.lock().unwrap().closed = true;
        cv.notify_one();
    }
}
type PaintState = (usize, Option<usize>, Option<Special>, usize);

struct Pane {
    model: Rc<RowsModel>,
    worker: Worker,
    generation: u64,
    /// Navigation intent only; refreshes and sorts must not invalidate a Shell lookup.
    navigation: u64,
    pending: Option<Mode>,
    /// A change notification arrived while a listing was in flight.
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
    filter: Option<(String, listing::Pattern)>,
    /// Ctrl+Alt+Shift+F: the walk of the tree, kept while the search bar or results are open.
    finder: Option<Session>,
    /// Ctrl+Alt+Shift+F: the list shows search results instead of the folder.
    found: Option<Found>,
    /// Where the cursor was at the last paint (listing, cursor, ".." / drive / gap, page).
    painted: Cell<Option<PaintState>>,
}
struct Session {
    id: u64,
    finder: finder::Finder,
    root: PathBuf,
    /// Too many items to keep in memory: queries run on Enter only.
    overflow: bool,
}
/// Search results of query `id`; they grow while the walk runs.
struct Found {
    id: u64,
    text: String,
    root: PathBuf,
    /// The folder view to return to.
    saved: Saved,
    /// Results not in the list yet: they wait while a sort or filter job is in flight,
    /// because that job's snapshot would replace them.
    backlog: Vec<Entry>,
    running: bool,
    /// The query is answered: sort once the backlog is in, retaining incomplete status.
    finished: Option<finder::Completion>,
    /// The list still shows the previous query (or the folder) until the first results
    /// come in, so typing does not blank it on every key.
    replace: bool,
}
/// Ctrl+Shift+D: two panes compared row by row.
struct Comparing {
    /// Old ("-", left / upper) and new ("+") pane.
    panes: [usize; 2],
    /// Second Ctrl+Shift+D: rows that are the same are left out.
    only_diff: bool,
    /// The listings as loaded; the panes show the rows the comparison keeps.
    base: [Arc<Snapshot>; 2],
    /// Sort order before the comparison, which shows both sides by name.
    sort: [(usize, bool); 2],
    checking: Option<FolderCheck>,
    folder_states: Option<compare::FolderStates>,
    counts: [usize; 4],
    pending: usize,
}

struct FolderCheck {
    stop: Arc<AtomicBool>,
    results: mpsc::Receiver<(Arc<PathBuf>, bool)>,
    timer: slint::Timer,
}

impl Drop for FolderCheck {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
/// Typing in the recursive search bar: the query runs once the keys pause this long.
const TYPING: Duration = Duration::from_millis(120);
/// "読み込み中…" waits this long: quick reloads (watch, after a delete) would only flicker.
const BUSY_DELAY: Duration = Duration::from_millis(300);
const LISTING_TIMEOUT: Duration = Duration::from_secs(20);
/// The find bar is open for `pane`.
struct Finding {
    pane: usize,
    /// 1 search (Ctrl+F), 2 filter (Ctrl+Shift+F), 3 recursive search (Ctrl+Alt+Shift+F).
    mode: i32,
    /// Entry the incremental search starts from.
    origin: usize,
    /// The filter before the bar opened, put back when it is cancelled.
    filter: Option<String>,
}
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
    bookmark_draft: Vec<(String, pathinput::Draft)>,
    agent: Agent,
    drives: Arc<Vec<Drive>>,
    menus: Option<ctxmenu::Menus>,
    /// Pane the open context menu belongs to.
    menu_pane: usize,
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
    /// The pane active before the current one: what Ctrl+Shift+D compares with.
    previous: usize,
    /// `--demo`: drives and volume names (this machine's) are not shown.
    demo: bool,
    /// Alt+Enter: the properties dialog, and how many have been opened (its id).
    props: Option<props::Props>,
    props_opened: u64,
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
    fn arm_listing_timeout(&self, p: usize) {
        let generation = self.panes[p].generation;
        self.panes[p]
            .deadline
            .start(slint::TimerMode::SingleShot, LISTING_TIMEOUT, move || {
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
        // Invalidate late replies; keep the last successful listing and its history.
        pane.generation += 1;
        pane.pending = None;
        pane.stale = false;
        pane.deadline.stop();
        pane.worker.cancel();
        self.busy(p, false);
        recovery::record(format!(
            "listing timeout: pane={}, generation={generation}, last_folder={}",
            p + 1,
            shown(&self.data(p).dir)
        ));
        self.fail("フォルダの応答がありません。接続を確認して F5 で再試行するか、別のフォルダを開いてください");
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
        self.save_config();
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
        self.save_config();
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
    /// The find bar for pane `p`, in `Finding::mode`.
    fn open_find(&mut self, p: usize, mode: i32) {
        // The compared rows are the two folders as they are: no filter or search results.
        if mode != 1 && self.compare_side(p).is_some() {
            self.message("比較中は使えません（Esc で比較を終了）");
            return;
        }
        let origin = self.panes[p].model.selection.borrow().current.unwrap_or(0);
        let text = match mode {
            2 => self.panes[p]
                .filter
                .as_ref()
                .map_or(String::new(), |(text, _)| text.clone()),
            3 => self.panes[p]
                .found
                .as_ref()
                .map_or_else(|| self.tree_search.clone(), |f| f.text.clone()),
            _ => self.search.clone(),
        };
        let filter = self.panes[p].filter.as_ref().map(|(text, _)| text.clone());
        self.finding = Some(Finding {
            pane: p,
            mode,
            origin,
            filter,
        });
        // The walk starts now, so the first keys find a good part of the tree read.
        if mode == 3 {
            self.session(p, false);
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_find_mode(mode);
            ui.set_find_text(text.into());
            ui.invoke_focus_find();
        }
    }
    /// While typing, search moves the cursor, the filter narrows the pane and the recursive
    /// search matches.
    fn find_edited(&mut self, text: &str) {
        if let Some(Finding { pane, mode: 3, .. }) = self.finding {
            self.query_typed(pane, text);
            return;
        }
        if let Some(Finding { pane, mode: 2, .. }) = self.finding {
            self.apply_filter(pane, text);
            return;
        }
        let Some(Finding {
            pane,
            mode: 1,
            origin,
            ..
        }) = self.finding
        else {
            return;
        };
        let Some(pattern) = listing::Pattern::new(text) else {
            return;
        };
        self.search = text.trim().to_string();
        let found = self.find(pane, &pattern, origin, true);
        self.message(if found {
            String::new()
        } else {
            format!("見つかりません: {}", text.trim())
        });
    }
    fn find_done(&mut self, ok: bool, text: &str) {
        let Some(finding) = self.finding.take() else {
            return;
        };
        if let Some(ui) = self.ui.upgrade() {
            ui.set_find_mode(0);
            ui.invoke_focus_pane(finding.pane as i32);
        }
        if finding.mode == 3 {
            // Enter shows the text at once; Esc goes back to the folder.
            self.typing.stop();
            if ok {
                self.query(finding.pane, text);
            } else {
                self.close_found(finding.pane);
            }
            if self.panes[finding.pane].found.is_none() {
                self.panes[finding.pane].finder = None;
            }
            return;
        }
        if finding.mode == 2 {
            // Esc (or erasing past the start) puts back the filter the bar opened with.
            if ok {
                self.apply_filter(finding.pane, text);
                self.filter_message(finding.pane, finding.filter.is_some());
            } else {
                self.apply_filter(finding.pane, finding.filter.as_deref().unwrap_or(""));
            }
            return;
        }
        if !ok {
            return;
        }
        if listing::Pattern::new(text).is_some() {
            self.search = text.trim().to_string();
            if self
                .ui
                .upgrade()
                .is_some_and(|ui| ui.get_message().is_empty())
            {
                self.message(format!(
                    "検索: {}（Ctrl+G で次へ、Ctrl+Shift+G で前へ）",
                    self.search
                ));
            }
        }
    }
    /// Ctrl+G in the search bar: further typing then refines from the new match.
    fn find_next_typing(&mut self, forward: bool) {
        let Some(Finding { pane, mode: 1, .. }) = self.finding else {
            return;
        };
        self.find_next(pane, forward);
        let current = self.panes[pane].model.selection.borrow().current;
        if let (Some(finding), Some(current)) = (&mut self.finding, current) {
            finding.origin = current;
        }
    }
    /// Ctrl+G / Ctrl+Shift+G: the next / previous match of the last search.
    fn find_next(&mut self, p: usize, forward: bool) {
        let Some(pattern) = listing::Pattern::new(&self.search) else {
            self.message("Ctrl+F で検索してください");
            return;
        };
        let count = self.data(p).rows.len();
        if count == 0 {
            return;
        }
        let model = &self.panes[p].model;
        let current = model
            .selection
            .borrow()
            .current
            .filter(|_| model.special.get().is_none());
        let start = match current {
            Some(i) if forward => i + 1,
            Some(i) => i + count - 1,
            None if forward => 0,
            None => count - 1,
        };
        if !self.find(p, &pattern, start % count, forward) {
            self.message(format!("見つかりません: {}", self.search));
        }
    }
    /// Puts the cursor on the first entry matching `pattern`, from `start` on (wrapping).
    fn find(&mut self, p: usize, pattern: &listing::Pattern, start: usize, forward: bool) -> bool {
        let data = self.data(p);
        let count = data.rows.len();
        let Some(index) = (0..count)
            .map(|step| {
                if forward {
                    (start + step) % count
                } else {
                    (start + count - step) % count
                }
            })
            .find(|&i| pattern.matches(&data.rows[i].name_fold))
        else {
            return false;
        };
        let model = &self.panes[p].model;
        model.special.set(None);
        model
            .selection
            .borrow_mut()
            .select(&data.rows, index, false, false, false);
        self.reveal(p, index);
        self.repaint(p);
        true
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
                .map_or(String::new(), |(text, _)| text.clone())
                .into(),
            search: self.panes[p]
                .found
                .as_ref()
                .map_or(String::new(), |f| f.text.clone())
                .into(),
            compare: match self.compare.as_ref().filter(|c| c.panes.contains(&p)) {
                Some(c) => {
                    let [old, new, differ, same] = c.counts;
                    let only = if c.only_diff {
                        "（差分のみ）"
                    } else {
                        ""
                    };
                    let pending = if c.pending > 0 {
                        format!(" …{}", c.pending)
                    } else {
                        String::new()
                    };
                    format!("-{old} +{new} ≠{differ} ={same}{pending}{only}")
                }
                None => String::new(),
            }
            .into(),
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
        // Comparing, the other pane's cursor and page follow the active one.
        let Some(c) = self
            .compare
            .as_ref()
            .filter(|c| p == self.active && c.panes.contains(&p))
        else {
            return;
        };
        let other = if c.panes[0] == p {
            c.panes[1]
        } else {
            c.panes[0]
        };
        let row = self.cursor_row(p);
        let model = &self.panes[other].model;
        match model.slot(row) {
            Some(Slot::Entry(i)) => {
                model.special.set(None);
                model.selection.borrow_mut().current = Some(i);
            }
            _ => model.special.set(Some(Special::Gap(row))),
        }
        let page = self.panes[p].model.page_start.get();
        if model.page_start.get() != page {
            model.page_start.set(page);
            model.notify.reset();
        }
        self.paint(other);
    }
    fn paint(&self, p: usize) {
        if let Some(ui) = self.ui.upgrade() {
            // Update the rows of the page in place; a reset would destroy mouse/double-click state.
            let model = &self.panes[p].model;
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
        let automatic = matches!(mode, Mode::Automatic);
        let show_hidden = self.config.show_hidden[p];
        let pane = &mut self.panes[p];
        if matches!(
            mode,
            Mode::New(_) | Mode::Back | Mode::Forward | Mode::Return(_)
        ) {
            pane.navigation += 1;
        }
        pane.fallback = None;
        // Any listing ends the search: its results are not a folder that can be re-read.
        // Back to the searched folder keeps the walk for the search bar still open.
        pane.found = None;
        if !matches!(mode, Mode::Return(_)) {
            pane.finder = None;
        }
        // Opening a folder drops the filter (see `complete`); refreshes keep it.
        let filter = match mode {
            Mode::New(_) | Mode::Back | Mode::Forward | Mode::Return(_) => None,
            _ => pane.filter.as_ref().map(|(_, f)| f.clone()),
        };
        pane.generation += 1;
        pane.pending = Some(mode);
        pane.worker.submit(Job {
            generation: pane.generation,
            path,
            source: None,
            column: pane.column,
            descending: pane.descending,
            show_hidden,
            filter,
            automatic,
        });
        self.busy(p, true);
        self.arm_listing_timeout(p);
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
        let source = self.data(p);
        let show_hidden = self.config.show_hidden[p];
        let pane = &mut self.panes[p];
        pane.generation += 1;
        pane.pending = Some(Mode::Sort);
        pane.worker.submit(Job {
            generation: pane.generation,
            path: source.dir.clone(),
            source: Some(source),
            column: pane.column,
            descending: pane.descending,
            show_hidden,
            filter: pane.filter.as_ref().map(|(_, f)| f.clone()),
            automatic: false,
        });
        self.busy(p, true);
        self.arm_listing_timeout(p);
    }
    /// Sets or clears (empty text) the filter of pane `p` and says so.
    fn set_filter(&mut self, p: usize, text: &str) {
        let had = self.panes[p].filter.is_some();
        self.apply_filter(p, text);
        self.filter_message(p, had);
    }
    fn filter_message(&self, p: usize, had: bool) {
        match &self.panes[p].filter {
            Some((text, _)) => self.message(format!("フィルター: {text}（Esc で解除）")),
            None if had => self.message("フィルターを解除しました"),
            None => {}
        }
    }
    /// Sets the filter of pane `p` without a message; the same text again keeps the rows.
    fn apply_filter(&mut self, p: usize, text: &str) {
        let filter = listing::Pattern::new(text).map(|f| (text.trim().to_string(), f));
        if filter.as_ref().map(|(text, _)| text)
            == self.panes[p].filter.as_ref().map(|(text, _)| text)
        {
            return;
        }
        self.panes[p].filter = filter;
        match &self.panes[p].pending {
            // A folder is loading: re-read it with the new filter once it is in.
            Some(mode) if !matches!(mode, Mode::Sort) => self.panes[p].stale = true,
            _ => self.rearrange(p),
        }
        self.repaint(p);
    }
    /// The walk below the folder shown (or below the root of the results), started when the
    /// search bar opens and reused for every query until `fresh` asks to read the disk again.
    fn session(&mut self, p: usize, fresh: bool) -> bool {
        let root = match &self.panes[p].found {
            Some(found) => found.root.clone(),
            None => self.data(p).dir.clone(),
        };
        if root.as_os_str().is_empty() {
            return false;
        }
        if !fresh
            && self.panes[p]
                .finder
                .as_ref()
                .is_some_and(|s| s.root == root)
        {
            return true;
        }
        self.searches += 1;
        let id = self.searches;
        let (show_hidden, follow) = (self.config.show_hidden[p], self.config.search_links);
        let finder = finder::Finder::start(
            root.clone(),
            show_hidden,
            follow,
            self.index_limit,
            move |event| post(Reply::Finder(p, id, event)),
        );
        self.panes[p].finder = Some(Session {
            id,
            finder,
            root,
            overflow: false,
        });
        true
    }
    /// Walks the tree again (F5, Alt+Z) and searches `text`.
    fn search_tree(&mut self, p: usize, text: &str) {
        if !self.session(p, true) {
            return;
        }
        if let Some(found) = &mut self.panes[p].found {
            found.text.clear();
        }
        self.query(p, text);
    }
    /// Typing in the recursive search bar: the query waits for a pause in the keys.
    /// Past the index limit every query reads the disk, so it waits for Enter.
    fn query_typed(&mut self, p: usize, text: &str) {
        if self.panes[p].finder.as_ref().is_some_and(|s| s.overflow) {
            return;
        }
        // Erasing the text to type another keeps the results; Enter on it (or Esc, or
        // Backspace twice) goes back to the folder.
        if text.trim().is_empty() {
            self.typing.stop();
            return;
        }
        let text = text.to_string();
        self.typing
            .start(slint::TimerMode::SingleShot, TYPING, move || {
                if let Some(c) = CONTROLLER.with(|c| c.borrow().clone()) {
                    let mut c = c.borrow_mut();
                    if c.finding
                        .as_ref()
                        .is_some_and(|f| f.pane == p && f.mode == 3)
                    {
                        c.query(p, &text);
                    }
                }
            });
    }
    /// Shows what matches `text` below the folder in pane `p`; empty text goes back.
    fn query(&mut self, p: usize, text: &str) {
        let text = text.trim();
        let Some(pattern) = listing::Pattern::new(text) else {
            self.close_found(p);
            return;
        };
        if self.panes[p].found.as_ref().is_some_and(|f| f.text == text) {
            return;
        }
        if self.panes[p]
            .pending
            .as_ref()
            .is_some_and(|m| !matches!(m, Mode::Sort))
        {
            self.message("フォルダの読み込み中です");
            return;
        }
        if !self.session(p, false) {
            return;
        }
        self.searches += 1;
        let id = self.searches;
        self.tree_search = text.to_string();
        let (dir, saved) = (self.data(p).dir.clone(), self.saved(p));
        let pane = &mut self.panes[p];
        if let Some(session) = &pane.finder {
            session.finder.query(id, pattern);
        }
        // A sort in flight is of the old results: its reply is dropped by the new generation.
        pane.generation += 1;
        pane.pending = None;
        pane.stale = false;
        match &mut pane.found {
            Some(found) => {
                found.id = id;
                found.text = text.to_string();
                found.backlog.clear();
                found.running = true;
                found.finished = None;
                found.replace = true;
            }
            None => {
                pane.filter = None;
                pane.found = Some(Found {
                    id,
                    text: text.to_string(),
                    root: dir,
                    saved,
                    backlog: Vec::new(),
                    running: true,
                    finished: None,
                    replace: true,
                });
            }
        }
        self.busy(p, true);
        self.repaint(p);
    }
    /// Leaves the search results for the folder as it was (Esc, "..", Backspace).
    fn close_found(&mut self, p: usize) {
        // The walk stays while the bar is open: the next keys search it again.
        if !self
            .finding
            .as_ref()
            .is_some_and(|f| f.pane == p && f.mode == 3)
        {
            self.panes[p].finder = None;
        }
        let Some(found) = self.panes[p].found.take() else {
            return;
        };
        if found.running {
            self.message("検索を中止しました");
        }
        self.navigate(p, found.root, Mode::Return(found.saved));
    }
    fn found(&mut self, p: usize, id: u64, batch: Vec<Entry>, done: Option<finder::Completion>) {
        let pane = &mut self.panes[p];
        let Some(found) = pane.found.as_mut().filter(|f| f.id == id) else {
            return;
        };
        found.backlog.extend(batch);
        if done.is_some() {
            found.running = false;
            found.finished = done;
        }
        if pane.pending.is_none() {
            self.flush_found(p);
        }
    }
    /// Adds the results that came in to the list; once the query is answered, sorts them.
    fn flush_found(&mut self, p: usize) {
        let pane = &mut self.panes[p];
        let Some(found) = pane.found.as_mut() else {
            return;
        };
        let batch = std::mem::take(&mut found.backlog);
        let finished = found.finished.take();
        let (text, running, root) = (found.text.clone(), found.running, found.root.clone());
        let replace = found.replace && (!batch.is_empty() || finished.is_some());
        if replace {
            found.replace = false;
        }
        let model = &pane.model;
        let filter = pane.filter.as_ref().map(|(_, f)| f);
        if replace {
            let (rows, unfiltered) = match filter {
                Some(filter) => (
                    batch
                        .iter()
                        .filter(|e| filter.matches_entry(e))
                        .cloned()
                        .collect(),
                    Some(Arc::new(batch)),
                ),
                None => (batch, None),
            };
            let volume = model.data.borrow().volume.clone();
            let mut snapshot = Snapshot::new(root, rows, volume);
            snapshot.unfiltered = unfiltered;
            let selection = Selection {
                current: (!snapshot.rows.is_empty()).then_some(0),
                ..Default::default()
            };
            model.special.set(
                (snapshot.rows.is_empty() && snapshot.offset() == 1).then_some(Special::Parent),
            );
            *model.selection.borrow_mut() = selection;
            *model.data.borrow_mut() = Arc::new(snapshot);
            model.page_start.set(0);
            model.notify.reset();
        } else if !batch.is_empty() {
            let first = {
                let mut data = model.data.borrow_mut();
                let snapshot = Arc::make_mut(&mut data);
                let shown: Vec<Entry> = match (&mut snapshot.unfiltered, filter) {
                    (Some(all), Some(filter)) => {
                        let shown = batch
                            .iter()
                            .filter(|e| filter.matches_entry(e))
                            .cloned()
                            .collect();
                        Arc::make_mut(all).extend(batch);
                        shown
                    }
                    _ => batch,
                };
                let start = snapshot.rows.len();
                let positions = Arc::make_mut(&mut snapshot.positions);
                for (i, e) in shown.iter().enumerate() {
                    positions.insert(e.path.clone(), start + i);
                }
                snapshot.rows.extend(shown);
                if model.selection.borrow().current.is_none() && !snapshot.rows.is_empty() {
                    model.selection.borrow_mut().current = Some(0);
                    model.special.set(None);
                }
                start + snapshot.offset()
            };
            // Rows past the page shown change nothing on screen (a reset would lose clicks).
            if first < model.page_start.get() + model.page_size.get().max(1) {
                model.notify.reset();
            }
        }
        match finished {
            Some(completion) => {
                let count = self.data(p).rows.len();
                let message = if completion.limited {
                    format!(
                        "検索: {text} … {}件で打ち切りました（Esc で戻る）",
                        finder::RESULT_LIMIT
                    )
                } else {
                    format!("検索: {text} … {count}件（Esc で戻る）")
                };
                if completion.unreadable > 0 {
                    self.fail(format!(
                        "{message}（{}フォルダを取得できないため結果は不完全です）",
                        completion.unreadable
                    ));
                } else {
                    self.message(message);
                }
                // The final sort; its reply ends the busy state.
                self.rearrange(p);
            }
            None => self.busy(p, running || self.panes[p].pending.is_some()),
        }
        self.repaint(p);
    }
    /// Ctrl+Shift+D: compare -> only the differences -> off.
    fn toggle_compare(&mut self) {
        match &mut self.compare {
            None => self.start_compare(),
            Some(c) if !c.only_diff => {
                c.only_diff = true;
                self.recompare();
                self.message("差分のみ表示（Ctrl+Shift+D でもう一度押すと比較を終了）");
            }
            Some(_) => self.end_compare(None),
        }
    }
    /// The active pane with the one active before it; the lower pane number is the old side.
    fn start_compare(&mut self) {
        let a = self.active;
        let b = if self.previous != a && self.previous < self.visible() {
            self.previous
        } else {
            (a + 1) % self.visible()
        };
        let panes = [a.min(b), a.max(b)];
        if panes.iter().any(|&p| self.panes[p].found.is_some()) {
            self.message("検索結果は比較できません");
            return;
        }
        if panes.iter().any(|&p| {
            self.panes[p]
                .pending
                .as_ref()
                .is_some_and(|m| !matches!(m, Mode::Sort))
        }) {
            self.message("フォルダの読み込み中です");
            return;
        }
        let sort = panes.map(|p| (self.panes[p].column, self.panes[p].descending));
        self.compare = Some(Comparing {
            panes,
            only_diff: false,
            base: panes.map(|p| self.data(p)),
            sort,
            checking: None,
            folder_states: None,
            counts: [0; 4],
            pending: 0,
        });
        // Both sides by name, so the rows line up; the reply of the sort compares.
        for p in panes {
            if (self.panes[p].column, self.panes[p].descending) != (0, false) {
                self.panes[p].column = 0;
                self.panes[p].descending = false;
                self.rearrange(p);
            }
        }
        self.recompare();
        self.message("比較中（Ctrl+Shift+D で差分のみ、Esc で終了）");
    }
    fn compare_side(&self, p: usize) -> Option<usize> {
        self.compare
            .as_ref()
            .and_then(|c| c.panes.iter().position(|&q| q == p))
    }
    /// Lines up the two listings again (after any reload of either side).
    fn recompare(&mut self) {
        let Some(c) = &mut self.compare else { return };
        if c.panes.iter().any(|&p| self.panes[p].pending.is_some()) {
            return;
        }
        let folders = c.folder_states.get_or_insert_with(|| {
            let pairs = compare::folder_pairs(&c.base[0].rows, &c.base[1].rows);
            let states = pairs
                .iter()
                .map(|[a, _]| (a.clone(), compare::FolderState::Pending))
                .collect();
            if !pairs.is_empty() {
                let (tx, results) = mpsc::channel();
                let stop = Arc::new(AtomicBool::new(false));
                let show_hidden = c.panes.iter().all(|&p| self.config.show_hidden[p]);
                // A slow folder can occupy one worker while the other completes later rows.
                let workers = pairs.len().min(2);
                let pairs = Arc::new(Mutex::new(pairs.into_iter()));
                for _ in 0..workers {
                    let (pairs, tx, stop) = (pairs.clone(), tx.clone(), stop.clone());
                    std::thread::spawn(move || {
                        while !stop.load(Ordering::Relaxed) {
                            let pair = pairs.lock().unwrap().next();
                            let Some([a, b]) = pair else { break };
                            let changed = compare::children_differ(&a, &b, show_hidden, &stop);
                            if tx.send((a, changed)).is_err() {
                                break;
                            }
                        }
                    });
                }
                let timer = slint::Timer::default();
                // Apply completed checks in order, batching bursts into one redraw.
                timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(40),
                    || {
                        if let Some(c) = CONTROLLER.with(|c| c.borrow().clone()) {
                            c.borrow_mut().apply_folder_checks();
                        }
                    },
                );
                c.checking = Some(FolderCheck {
                    stop,
                    results,
                    timer,
                });
            }
            states
        });
        let (aligned, shown) =
            compare::align(&c.base[0].rows, &c.base[1].rows, c.only_diff, folders);
        c.counts = aligned.counts;
        c.pending = aligned.pending;
        let aligned = Rc::new(aligned);
        let panes = c.panes;
        if panes.iter().all(|&p| {
            self.panes[p]
                .model
                .compare
                .borrow()
                .as_ref()
                .is_some_and(|(previous, _)| previous.pairs == aligned.pairs)
        }) {
            // The displayed entries have the same indexes. Update their markers
            // in place so background results do not disrupt an ongoing click.
            for (side, p) in panes.into_iter().enumerate() {
                *self.panes[p].model.compare.borrow_mut() = Some((aligned.clone(), side));
                self.paint(p);
            }
            return;
        }
        // The cursor stays on its item (or its row, when the item is gone).
        let side = if self.active == c.panes[1] { 1 } else { 0 };
        let model = &self.panes[c.panes[side]].model;
        let old_row = match model.special.get() {
            Some(special) => model.special_row(special),
            None => model
                .selection
                .borrow()
                .current
                .map_or(0, |i| model.entry_row(i)),
        };
        let focus = (model.special.get().is_none())
            .then(|| {
                model
                    .selection
                    .borrow()
                    .current
                    .and_then(|i| model.data.borrow().rows.get(i).map(|e| e.path.clone()))
            })
            .flatten();
        for (s, rows) in shown.into_iter().enumerate() {
            let p = c.panes[s];
            let base = &c.base[s];
            let snapshot = Snapshot::new(base.dir.clone(), rows, base.volume.clone());
            let model = &self.panes[p].model;
            let old = model.selection.borrow().clone();
            let mut selection = Selection::only(
                snapshot
                    .rows
                    .iter()
                    .filter(|e| old.contains(&e.path))
                    .map(|e| e.path.clone()),
            );
            selection.anchor = old.anchor.and_then(|i| {
                let data = model.data.borrow();
                snapshot.positions.get(&data.rows.get(i)?.path).copied()
            });
            *model.selection.borrow_mut() = selection;
            *model.data.borrow_mut() = Arc::new(snapshot);
            *model.compare.borrow_mut() = Some((aligned.clone(), s));
        }
        let row = focus
            .and_then(|path| {
                self.panes[c.panes[side]]
                    .model
                    .data
                    .borrow()
                    .positions
                    .get(&path)
                    .copied()
            })
            .and_then(|i| aligned.row_of(side, i))
            .unwrap_or(old_row)
            .min(aligned.pairs.len().saturating_sub(1));
        for p in panes {
            let model = &self.panes[p].model;
            match model.slot(row) {
                Some(Slot::Entry(i)) => {
                    model.special.set(None);
                    model.selection.borrow_mut().current = Some(i);
                }
                _ => model.special.set(Some(Special::Gap(row))),
            }
            model.show_page_of(row);
            model.notify.reset();
            self.paint(p);
        }
    }
    fn apply_folder_checks(&mut self) {
        let Some(c) = &mut self.compare else { return };
        let (Some(check), Some(states)) = (&c.checking, &mut c.folder_states) else {
            return;
        };
        let mut updated = false;
        loop {
            match check.results.try_recv() {
                Ok((path, true)) => {
                    states.insert(path, compare::FolderState::Changed);
                    updated = true;
                }
                Ok((path, false)) => {
                    states.remove(&path);
                    updated = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    check.timer.stop();
                    c.checking = None;
                    break;
                }
            }
        }
        if updated {
            self.recompare();
        }
    }
    /// Back to the folders as loaded. `keep`: a pane that opened another folder (its list
    /// is already the new one).
    fn end_compare(&mut self, keep: Option<usize>) {
        let Some(c) = self.compare.take() else { return };
        drop(c.checking);
        for (s, &p) in c.panes.iter().enumerate() {
            let model = &self.panes[p].model;
            *model.compare.borrow_mut() = None;
            if keep == Some(p) {
                continue;
            }
            let current = (model.special.get().is_none())
                .then(|| {
                    model
                        .selection
                        .borrow()
                        .current
                        .and_then(|i| model.data.borrow().rows.get(i).map(|e| e.path.clone()))
                })
                .flatten();
            let base = c.base[s].clone();
            {
                let mut selection = model.selection.borrow_mut();
                selection.current = current
                    .and_then(|path| base.positions.get(&path).copied())
                    .or_else(|| (!base.rows.is_empty()).then_some(0));
                selection.anchor = None;
            }
            model
                .special
                .set((base.rows.is_empty() && base.offset() == 1).then_some(Special::Parent));
            *model.data.borrow_mut() = base;
            model.page_start.set(0);
            model.notify.reset();
            if c.sort[s] != (0, false) {
                (self.panes[p].column, self.panes[p].descending) = c.sort[s];
                self.rearrange(p);
            } else if let Some(i) = self.panes[p].model.selection.borrow().current {
                self.reveal(p, i);
            }
            self.paint(p);
        }
        self.message("比較を終了しました");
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
    fn sync_agent(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let panes = if self.config.agent_panes {
            " + ほかのペイン"
        } else {
            ""
        };
        let access = match self.config.agent_access {
            agent::Access::Folder => format!("書き込み: 表示中のフォルダ以下{panes} · ネット遮断"),
            agent::Access::Extra => format!(
                "書き込み: 表示中のフォルダ以下{panes} + 追加{}件 · ネット遮断",
                self.config.agent_folders.len()
            ),
            agent::Access::Full => "制限なし（サンドボックス解除）".to_string(),
        };
        let cli = match &self.agent.version {
            Some(Ok(version)) => format!("Codex {version}"),
            Some(Err(_)) => "Codex（見つかりません）".to_string(),
            None => "Codex".to_string(),
        };
        ui.set_agent_cli(cli.into());
        // Closed panel: the history line shows that a run goes on.
        let badge = match &self.agent.run {
            Some(_) if !ui.get_agent_open() => format!(
                "エージェント実行中{}秒",
                self.agent.started.elapsed().as_secs()
            ),
            _ => String::new(),
        };
        ui.set_agent_badge(badge.into());
        ui.set_agent_access(access.into());
        ui.set_agent_danger(self.config.agent_access == agent::Access::Full);
        ui.set_agent_running(self.agent.run.is_some());
        let status = match &self.agent.run {
            Some(_) => format!(
                "{}秒  {}",
                self.agent.started.elapsed().as_secs(),
                self.agent.status
            ),
            None => self.agent.status.clone(),
        };
        ui.set_agent_status(status.into());
    }
    fn agent_line(&self, kind: agent::Kind, text: String) {
        let kind = match kind {
            agent::Kind::Step => 1,
            agent::Kind::Message => 2,
            agent::Kind::Error => 3,
            agent::Kind::Info => 4,
        };
        self.agent_push(kind, text);
    }
    fn agent_push(&self, kind: i32, text: String) {
        let lines = &self.agent.lines;
        let mut bytes = lines.iter().map(|line| line.text.len()).sum::<usize>();
        while lines.row_count() > 0
            && (lines.row_count() >= AGENT_LINES
                || bytes.saturating_add(text.len()) > AGENT_LOG_BYTES)
        {
            bytes -= lines.row_data(0).unwrap().text.len();
            lines.remove(0);
        }
        lines.push(AgentLine {
            kind,
            text: text.trim_end().into(),
        });
    }
    /// Ctrl+I, the File menu or a double-click on the history line. Nothing when turned off.
    fn open_agent(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if !self.config.agent_enabled {
            return;
        }
        ui.set_agent_lines(ModelRc::from(self.agent.lines.clone()));
        ui.set_agent_open(true);
        self.agent_version();
        self.sync_agent();
        ui.invoke_focus_agent();
    }
    /// Ctrl+I: opens the panel, or closes it when open (Esc closes it too).
    fn toggle_agent(&mut self) {
        if self.ui.upgrade().is_some_and(|ui| ui.get_agent_open()) {
            self.close_agent();
        } else {
            self.open_agent();
        }
    }
    /// Asks the CLI for its version once (again after the settings change its program).
    fn agent_version(&mut self) {
        // Turned off: the CLI is never started, whatever the caller.
        if !self.config.agent_enabled || self.agent.version.is_some() || self.agent.version_asked {
            return;
        }
        self.agent.version_asked = true;
        let program = self.config.agent_path.clone();
        std::thread::spawn(move || {
            post(Reply::AgentVersion(agent::version(program.as_deref())));
        });
    }
    /// Esc or ✕: a run goes on, and the history line says so until it ends.
    fn close_agent(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_agent_open(false);
            ui.invoke_focus_pane(self.active as i32);
        }
        self.sync_agent();
    }
    /// ↑ / ↓ in the input: earlier requests; past the newest, what was being typed.
    fn agent_recall(&mut self, older: bool, current: &str) -> String {
        let agent = &mut self.agent;
        let last = agent.history.len().checked_sub(1);
        let next = match (agent.recall, older) {
            (_, _) if last.is_none() => return current.to_string(),
            (None, false) => return current.to_string(),
            (None, true) => {
                agent.draft = current.to_string();
                last
            }
            (Some(i), true) => Some(i.saturating_sub(1)),
            (Some(i), false) if Some(i) < last => Some(i + 1),
            (Some(_), false) => None,
        };
        agent.recall = next;
        match next {
            Some(i) => agent.history[i].clone(),
            None => std::mem::take(&mut agent.draft),
        }
    }
    /// Sends `text` with the active pane's folder and selection. False keeps the text in the
    /// field (nothing was sent).
    fn agent_send(&mut self, text: &str) -> bool {
        let text = text.trim();
        if text.is_empty() || !self.config.agent_enabled {
            return false;
        }
        if self.agent.run.is_some() {
            self.message("エージェントの実行中です。終わるか中断してから送ってください");
            return false;
        }
        let p = self.active;
        let data = self.data(p);
        if data.dir.as_os_str().is_empty() {
            self.message("フォルダを開いてから依頼してください");
            return false;
        }
        let cwd = match shell::os_path(&data.dir) {
            Ok(dir) => dir,
            Err(e) => {
                self.fail(e);
                return false;
            }
        };
        // Nothing selected: the cursor item, as the context menu does.
        let cursor = self.selected_paths(p).is_empty();
        let selection: Vec<PathBuf> =
            match self.targets(p).iter().map(|p| shell::os_path(p)).collect() {
                Ok(selection) => selection,
                Err(e) => {
                    self.fail(e);
                    return false;
                }
            };
        let passed = match (cursor, selection.first()) {
            (true, Some(item)) => format!(
                "カーソル: {}",
                listing::visible(
                    &item
                        .file_name()
                        .map_or_else(|| display(item), |n| n.to_string_lossy().into_owned())
                )
            ),
            (true, None) => "選択なし".to_string(),
            (false, _) => format!("選択{}件", selection.len()),
        };
        // The other shown panes, for "the other pane" in a request (writable when allowed).
        let mut panes: Vec<PathBuf> = Vec::new();
        for q in (0..self.visible()).filter(|&q| q != p) {
            let dir = self.data(q).dir.clone();
            if let Some(dir) = shell::os_path(&dir)
                .ok()
                .filter(|d| !d.as_os_str().is_empty() && *d != cwd)
                && !panes.contains(&dir)
            {
                panes.push(dir);
            }
        }
        let panes_writable =
            self.config.agent_panes && self.config.agent_access != agent::Access::Full;
        let others = if panes_writable && !panes.is_empty() {
            format!("  ·  ほかのペイン{}件にも書き込み可", panes.len())
        } else {
            String::new()
        };
        self.agent_push(1, format!("{}  ·  {passed}{others}", shown(&cwd)));
        self.agent_push(0, format!("› {text}"));
        if self.agent.history.last().is_none_or(|last| last != text) {
            self.agent.history.push(text.to_string());
            if self.agent.history.len() > AGENT_HISTORY {
                self.agent.history.remove(0);
            }
        }
        self.agent.recall = None;
        self.agent.draft.clear();
        let request = agent::Request {
            program: self.config.agent_path.clone(),
            cwd,
            selection,
            cursor,
            text: text.to_string(),
            access: self.config.agent_access,
            extra: self.config.agent_folders.clone(),
            panes,
            panes_writable,
            memory: self.config.agent_memory(),
            approved: self.config.agent_memory_approved.clone(),
            session: self.agent.session.clone(),
        };
        self.agent.id += 1;
        let id = self.agent.id;
        self.agent.run = Some(agent::start(request, move |event| {
            // One outstanding UI event: even a stream of small records must not
            // build an unbounded event-loop queue while the UI is busy.
            let (tx, rx) = mpsc::channel();
            slint::invoke_from_event_loop(move || {
                let accepted = CONTROLLER.with(|cell| {
                    let controller = cell.borrow().clone();
                    if let Some(c) = controller {
                        c.borrow_mut().handle(Reply::Agent(id, event));
                        true
                    } else {
                        false
                    }
                });
                let _ = tx.send(accepted);
            })
            .is_ok()
                && rx.recv().unwrap_or(false)
        }));
        self.agent.started = Instant::now();
        self.agent.status = "起動中…".into();
        self.agent
            .clock
            .start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
                if let Some(c) = CONTROLLER.with(|c| c.borrow().clone())
                    && let Ok(c) = c.try_borrow()
                {
                    c.sync_agent();
                }
            });
        self.sync_agent();
        true
    }
    fn agent_cancel(&mut self) {
        if let Some(run) = &self.agent.run {
            run.cancel();
            self.agent.status = "中断しています…".into();
            self.sync_agent();
        }
    }
    /// 新しい会話: forgets the conversation (stopping a run that goes on) and clears the log.
    fn agent_new(&mut self) {
        if let Some(run) = self.agent.run.take() {
            run.cancel();
            self.agent.clock.stop();
            self.agent.id += 1;
        }
        self.agent.session = None;
        self.agent.lines.clear();
        self.agent.status = String::new();
        self.sync_agent();
    }
    /// コピー: the whole log as shown, one line per row.
    fn agent_copy(&self) {
        let lines: Vec<String> = self
            .agent
            .lines
            .iter()
            .map(|line| line.text.to_string())
            .collect();
        if lines.is_empty() {
            self.message("コピーする会話がありません");
            return;
        }
        self.clipboard_text(&lines.join("\r\n"), "エージェントの会話をコピーしました");
    }
    fn agent_event(&mut self, id: u64, event: agent::Event) {
        // A run 新しい会話 left behind still has its memory change asked about.
        if id != self.agent.id && !matches!(event, agent::Event::Memory(_)) {
            return;
        }
        match event {
            agent::Event::Memory(text) => self.memory_changed(text),
            agent::Event::Session(session) => self.agent.session = Some(session),
            agent::Event::Status(status) => {
                self.agent.status = status;
                self.sync_agent();
            }
            agent::Event::Log(kind, text) => self.agent_line(kind, text),
            agent::Event::Finished(outcome) => {
                self.agent.run = None;
                self.agent.clock.stop();
                let seconds = self.agent.started.elapsed().as_secs();
                match outcome {
                    agent::Outcome::Done => {
                        self.agent.status = format!("完了（{seconds}秒）");
                        self.message("エージェント: 完了しました");
                    }
                    agent::Outcome::Cancelled => {
                        self.agent_push(4, "中断しました".into());
                        self.agent.status = "中断しました".into();
                        self.message("エージェント: 中断しました");
                    }
                    agent::Outcome::MemoryPending => {
                        self.agent_push(4, "メモリの変更を確認してから送り直してください（↑ で依頼を呼び出せます）".into());
                        self.agent.status = "メモリの確認待ち".into();
                    }
                    agent::Outcome::Failed(error) => {
                        let first = error.lines().next().unwrap_or_default().to_string();
                        let lower = error.to_lowercase();
                        self.agent_push(3, error);
                        if ["login", "log in", "sign in", "unauthorized", "401", "auth"]
                            .iter()
                            .any(|w| lower.contains(w))
                        {
                            self.agent_push(4, "サインインが必要かもしれません。ターミナルで codex login を実行してください".into());
                        }
                        self.agent.status = "エラー".into();
                        self.fail(format!("エージェント: {first}"));
                    }
                }
                self.sync_agent();
                // Folders the watch does not cover (other panes' parents, moved-to places)
                // show the agent's changes too.
                self.refresh_shown(None);
            }
        }
    }
    /// The memory file no longer holds the accepted text: show what changed.
    fn memory_changed(&mut self, text: String) {
        let Some(ui) = self.ui.upgrade() else { return };
        let approved = self
            .config
            .agent_memory_approved
            .clone()
            .unwrap_or_default();
        let diff = agent::memory_diff(&approved, &text);
        if diff.is_empty() {
            // Only line ends: nothing anyone could be told to do.
            self.config.agent_memory_approved = Some(text);
            if let Err(e) = self.config.save() {
                self.fail(format!("設定を保存できません: {e}"));
            }
            return;
        }
        let lines: Vec<AgentLine> = diff
            .into_iter()
            .map(|(kind, text)| {
                let text = match kind {
                    1 => format!("+ {text}"),
                    2 => format!("- {text}"),
                    3 => "⋯".to_string(),
                    _ => format!("  {text}"),
                };
                AgentLine {
                    kind,
                    text: text.into(),
                }
            })
            .collect();
        self.agent.memory = Some(text);
        ui.set_memory_file(pathinput::display(&self.config.agent_memory()).into());
        ui.set_memory_lines(ModelRc::from(Rc::new(slint::VecModel::from(lines))));
        ui.set_memory_open(true);
        ui.invoke_focus_memory();
        self.apply_opacity();
    }
    /// 0 採用, 1 元に戻す, 2 あとで (the next request asks again).
    fn memory_answer(&mut self, code: i32) {
        let Some(text) = self.agent.memory.take() else {
            return;
        };
        match code {
            0 => {
                self.config.agent_memory_approved = Some(text);
                match self.config.save() {
                    Ok(()) => self.message("メモリの変更を採用しました"),
                    Err(e) => self.fail(format!("設定を保存できません: {e}")),
                }
            }
            1 => {
                let file = self.config.agent_memory();
                let approved = self
                    .config
                    .agent_memory_approved
                    .clone()
                    .unwrap_or_default();
                std::thread::spawn(move || {
                    post(Reply::MemoryRestored(
                        std::fs::write(&file, approved).map_err(|e| e.to_string()),
                    ))
                });
            }
            _ => self.message("メモリの変更は保留中です。次の依頼の前にもう一度確認します"),
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_memory_open(false);
            if ui.get_agent_open() {
                ui.invoke_focus_agent();
            } else {
                ui.invoke_focus_pane(self.active as i32);
            }
        }
        self.apply_opacity();
    }
    /// Reloads the shown folders after our own operation: change notifications never arrive
    /// on some shares (WSL's \\wsl$), so the watch alone would leave deleted items listed.
    fn refresh_shown(&mut self, except: Option<usize>) {
        for p in 0..self.visible() {
            let dir = self.data(p).dir.clone();
            if Some(p) == except || dir.as_os_str().is_empty() || self.panes[p].found.is_some() {
                continue;
            }
            if self.panes[p].pending.is_some() {
                self.panes[p].stale = true;
            } else {
                self.navigate(p, dir, Mode::Automatic);
            }
        }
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
                pane.pending = None;
                pane.stale = false;
                pane.deadline.stop();
                pane.watch = None;
                pane.wsl_paused = true;
                self.busy(p, false);
                self.message(reason);
            }
            Reply::Resumed => self.resumed(),
            Reply::RecoverRendering(reason) => {
                recovery::record(format!("render recovery requested: {reason}"));
                self.render_rebuild.request(reason);
            }
            Reply::Listing(p, generation, result) => self.complete(p, generation, result),
            Reply::Finder(p, session, event) => {
                let Some(current) = self.panes[p].finder.as_mut().filter(|s| s.id == session)
                else {
                    return;
                };
                match event {
                    finder::Event::Found(id, batch, done) => self.found(p, id, batch, done),
                    finder::Event::Overflow => {
                        current.overflow = true;
                        self.message(format!(
                            "{}件を超えるため入力中の絞り込みを止めました。Enter で検索します",
                            self.index_limit
                        ));
                    }
                    finder::Event::Icons => self.repaint(p),
                }
            }
            Reply::Changed(p, dir) => {
                // Search results stay as found; F5 searches again.
                if self.data(p).dir != dir || self.panes[p].found.is_some() {
                    return;
                }
                if self.panes[p].pending.is_some() {
                    self.panes[p].stale = true;
                } else {
                    self.navigate(p, dir, Mode::Automatic);
                }
            }
            Reply::Ask(p, question, reply) => self.ask(p, question, reply),
            Reply::Pasted(p, dir, before, targets, result) => {
                self.operations -= 1;
                let moved = result.as_ref().is_ok_and(|o| o.moved);
                match result {
                    Ok(outcome) => {
                        let verb = if outcome.moved { "移動" } else { "コピー" };
                        let failed = outcome.missed || outcome.inside > 0;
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
                if self.data(p).dir == dir
                    && self.panes[p].pending.is_none()
                    && self.panes[p].found.is_none()
                {
                    self.navigate(p, dir, Mode::Pasted(before, Arc::new(targets)));
                }
                // The moved items' source folder.
                if moved {
                    self.refresh_shown(Some(p));
                }
            }
            Reply::Deleting => self.confirming -= 1,
            Reply::Deleted(result, answered) => {
                self.operations -= 1;
                if !answered {
                    self.confirming -= 1;
                }
                match result {
                    Ok(false) => self.message("削除しました"),
                    Ok(true) => self.message("削除は中止またはスキップを含みます"),
                    Err(e) => self.fail(format!("削除できません: {e}")),
                }
                self.refresh_shown(None);
            }
            Reply::Icons(p) => self.repaint(p),
            Reply::Drives(_) if self.demo => {}
            Reply::Drives(drives) => self.set_drives(drives),
            Reply::Menu(outcome) => {
                let p = self.menu_pane;
                match outcome {
                    ctxmenu::Outcome::Paste(dir) => self.paste_into(p, Some(dir)),
                    ctxmenu::Outcome::Rename(path) => self.open_name(p, NameKind::Rename(path)),
                    ctxmenu::Outcome::Done => self.refresh_shown(None),
                    ctxmenu::Outcome::Failed(e) => {
                        self.fail(format!("メニューを実行できません: {e}"))
                    }
                }
            }
            Reply::Made(p, dir, _before, result) => match result {
                Ok(path) => {
                    self.message(format!("完了: {}", shown(&path)));
                    if self.data(p).dir == dir
                        && self.panes[p].pending.as_ref().is_none_or(|mode| {
                            matches!(
                                mode,
                                Mode::Refresh | Mode::Automatic | Mode::Sort | Mode::Made(_)
                            )
                        })
                        && self.panes[p].found.is_none()
                    {
                        self.navigate(p, dir, Mode::Made(Arc::new(path)));
                    }
                }
                Err(e) => self.fail(format!("できませんでした: {e}")),
            },
            Reply::Picked(i, path) if i >= BOOKMARK_FOLDER => {
                self.bookmark_picked(i - BOOKMARK_FOLDER, &path)
            }
            Reply::Picked(i, path) => {
                if !self.ui.upgrade().is_some_and(|ui| ui.get_settings_open()) {
                    return;
                }
                if i == AGENT_FOLDER {
                    let path = shell::shell_path(&path);
                    if !self.settings_agent_folders.contains(&path) {
                        self.settings_agent_folders.push(path);
                    }
                    self.settings_agent_rows();
                } else {
                    self.settings[i] = pathinput::Draft::Saved(Some(path));
                    self.settings_rows();
                }
            }
            Reply::Agent(id, event) => self.agent_event(id, event),
            Reply::AgentVersion(version) => {
                self.agent.version = Some(version);
                self.sync_agent();
            }
            Reply::MemoryBaseline(text) => {
                if self.config.agent_memory_approved.is_none() {
                    self.config.agent_memory_approved = Some(text);
                    if let Err(e) = self.config.save() {
                        self.fail(format!("設定を保存できません: {e}"));
                    }
                }
            }
            Reply::MemoryRestored(result) => match result {
                Ok(()) => self.message("メモリを元に戻しました"),
                Err(e) => self.fail(format!("メモリを元に戻せません: {e}")),
            },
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
            Reply::PropsShow(id) => self.props_show(id),
            Reply::Hash(id, hashing) => self.props_hash(id, hashing),
            Reply::Usage(id, measuring) => self.props_usage(id, measuring),
        }
    }
    fn complete(&mut self, p: usize, generation: u64, result: Result<Arc<Snapshot>, String>) {
        if generation != self.panes[p].generation {
            return;
        }
        self.panes[p].deadline.stop();
        let mode = self.panes[p].pending.take().unwrap_or(Mode::Refresh);
        let reloaded = !matches!(&mode, Mode::Sort);
        let focus_list = matches!(
            &mode,
            Mode::New(_) | Mode::Back | Mode::Forward | Mode::Return(_)
        );
        // Opened with no item to show: the cursor starts on "..".
        let entered = matches!(&mode, Mode::New(None));
        let made = matches!(&mode, Mode::Made(_));
        self.busy(p, false);
        let data = match result {
            Ok(data) => data,
            Err(e) => {
                // A remembered folder that is gone: the drive's root instead.
                if let Some(root) = self.panes[p].fallback.take() {
                    self.navigate(p, root, Mode::New(None));
                    return;
                }
                self.fail(format!("フォルダを開けません: {e}"));
                return;
            }
        };
        if std::mem::take(&mut self.panes[p].wsl_paused) {
            self.message(if shell::wsl_distribution(&data.dir).is_some() {
                "WSLに再接続しました"
            } else {
                ""
            });
        }
        if focus_list {
            // The job for an opened folder ran without the filter.
            self.panes[p].filter = None;
        }
        // A focus-triggered reload can finish between the two clicks. Keep the
        // existing TouchAreas when each row still represents the same item;
        // resetting the model would discard their press/double-click state.
        let same_rows = {
            let model = &self.panes[p].model;
            let previous = model.data.borrow();
            model.compare.borrow().is_none()
                && previous.dir == data.dir
                && previous.rows.len() == data.rows.len()
                && previous
                    .rows
                    .iter()
                    .zip(&data.rows)
                    .all(|(a, b)| a.path == b.path)
        };
        // Comparing: this pane shows its plain list until `recompare` lines it up again.
        *self.panes[p].model.compare.borrow_mut() = None;
        let old = self.saved(p);
        let old_current = self.panes[p].model.selection.borrow().current;
        let changed = old.path != data.dir;
        if changed && self.panes[p].found.is_none() {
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
        let restore = match mode {
            Mode::Back => {
                let saved = self.panes[p].back.pop();
                self.panes[p].forward.push(old.clone());
                saved
            }
            Mode::Forward => {
                let saved = self.panes[p].forward.pop();
                self.panes[p].back.push(old.clone());
                saved
            }
            Mode::Refresh | Mode::Automatic | Mode::Sort => Some(old.clone()),
            Mode::Made(path) => Some(Saved {
                path: data.dir.clone(),
                selection: Selection::only([path.clone()]),
                current: Some(path.clone()),
                anchor: Some(path),
            }),
            Mode::Return(saved) => Some(saved),
            Mode::Pasted(before, targets) => {
                let added: Vec<_> = data
                    .rows
                    .iter()
                    .filter(|e| !before.contains_key(&e.path) || targets.contains(&e.path))
                    .map(|e| e.path.clone())
                    .collect();
                if added.is_empty() {
                    Some(old.clone())
                } else {
                    Some(Saved {
                        path: data.dir.clone(),
                        current: added.first().cloned(),
                        anchor: added.first().cloned(),
                        selection: Selection::only(added),
                    })
                }
            }
            Mode::New(focus) => {
                if changed && !old.path.as_os_str().is_empty() {
                    self.panes[p].back.push(old.clone());
                    self.panes[p].forward.clear();
                }
                if !changed {
                    Some(old.clone())
                } else {
                    focus.map(|path| Saved {
                        path: data.dir.clone(),
                        selection: Selection::only([path.clone()]),
                        current: Some(path),
                        anchor: None,
                    })
                }
            }
        };
        let mut selection = restore
            .as_ref()
            .map(|s| s.selection.clone())
            .unwrap_or_default();
        selection.current = restore
            .as_ref()
            .and_then(|s| s.current.as_ref())
            .and_then(|p| data.positions.get(p).copied())
            // The focused item was removed (moved away, deleted): stay at the same position.
            .or_else(|| (!changed).then_some(old_current).flatten())
            .map(|i| i.min(data.rows.len().saturating_sub(1)))
            .or_else(|| (!data.rows.is_empty()).then_some(0))
            .filter(|_| !data.rows.is_empty());
        selection.anchor = restore
            .as_ref()
            .and_then(|s| s.anchor.as_ref())
            .and_then(|p| data.positions.get(p).copied());
        selection
            .exceptions
            .retain(|p| data.positions.contains_key(p));
        selection.deferred = None;
        selection.selected_count = if selection.all {
            data.rows
                .iter()
                .filter(|e| selection.contains(&e.path))
                .count()
        } else {
            selection.exceptions.len()
        };
        // Keep the cursor on ".." or a drive across refresh; an empty folder puts it on "..",
        // and so does opening one, so a repeated Enter never starts the first program in it.
        let drives = self.panes[p].model.drives.borrow().len();
        let special = if data.offset() == 1 && data.rows.is_empty() {
            Some(Special::Parent)
        } else if made {
            None
        } else if changed {
            (entered && data.offset() == 1).then_some(Special::Parent)
        } else {
            self.panes[p].model.special.get().filter(|s| match s {
                Special::Parent => data.offset() == 1,
                Special::Drive(i) => *i < drives,
                Special::Gap(_) => false,
            })
        };
        if special.is_none() {
            selection.select_current_if_empty(&data.rows);
        }
        let reveal = if special.is_some() {
            None
        } else {
            selection.current
        };
        let pane = &mut self.panes[p];
        pane.model.special.set(special);
        *pane.model.selection.borrow_mut() = selection;
        *pane.model.data.borrow_mut() = data.clone();
        if changed {
            pane.model.page_start.set(0);
        }
        let page_changed = pane.model.show_page_of(pane.model.page_start.get());
        if !same_rows || page_changed {
            pane.model.notify.reset();
        }
        if pane.back.len() > 64 {
            pane.back.remove(0);
        }
        if pane.forward.len() > 64 {
            pane.forward.remove(0);
        }
        if changed
            || !pane.watch.as_ref().is_some_and(shell::Watch::is_alive)
            || (reloaded && shell::wsl_distribution(&data.dir).is_some())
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
        if let Some(ui) = self.ui.upgrade() {
            let crumbs: Vec<slint::SharedString> = Self::crumbs(&data.dir)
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
        if let Some(i) = reveal {
            self.reveal(p, i);
        }
        if let Some(special) = special {
            self.reveal_row(p, self.panes[p].model.special_row(special));
        }
        self.repaint(p);
        // Comparing: another folder ends it; a reload (watch, paste, F5) compares again.
        if let Some(side) = self.compare_side(p) {
            if changed {
                self.end_compare(Some(p));
            } else {
                if let Some(c) = &mut self.compare {
                    c.base[side] = data.clone();
                    c.folder_states = None;
                    c.checking = None;
                }
                self.recompare();
            }
        }
        if stale {
            self.navigate(p, data.dir.clone(), Mode::Automatic);
        }
        // Results that came in during a sort or filter of the search results.
        if self.panes[p].found.is_some() {
            self.flush_found(p);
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
        model.special.set(None);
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
        self.menu_pane = p;
        match &self.menus {
            Some(menus) => menus.show(ctxmenu::Request {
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
            Some(Special::Drive(i)) if self.selected_paths(p).is_empty() => {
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
            taken,
            before: data.positions.clone(),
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
            before,
            ..
        } = naming;
        if let NameKind::Rename(old) = &kind
            && old.file_name().is_some_and(|n| n == name.as_str())
        {
            return;
        }
        std::thread::spawn(move || {
            let target = dir.join(&name);
            let result = match kind {
                NameKind::Rename(old) => shell::rename(&old, &name).map(|_| target),
                NameKind::NewFolder => std::fs::create_dir(&target)
                    .map(|_| target)
                    .map_err(|e| e.to_string()),
                NameKind::NewFile => std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map(|_| target)
                    .map_err(|e| e.to_string()),
            };
            post(Reply::Made(pane, dir, before, result));
        });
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
                        icon: rows::icon_image(&drive.icon, &drive.icon),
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
        self.save_config();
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
        let before = data.positions.clone();
        self.operations += 1;
        self.message(format!("貼り付け中 → {}", shown(&dir)));
        std::thread::spawn(move || paste_job(p, dir, before));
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
            let kind = if m.directory {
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
            },
            stem: paste::stem_len(&q.auto_name, q.from.directory) as i32,
            existing_path: shown(&q.target).into(),
            existing_detail: detail(&q.to, q.to.modified > q.from.modified).into(),
            incoming_label: if q.moved {
                "移動する項目:"
            } else {
                "コピーする項目:"
            }
            .into(),
            incoming_path: shown(&q.source).into(),
            incoming_detail: detail(&q.from, q.from.modified > q.to.modified).into(),
            rename: q.auto_name.clone().into(),
            name: name.into(),
            replaceable: q.replaceable,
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
            (4, Kind::Folder) => Answer::Merge,
            (5, Kind::Folder) => Answer::Replace,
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
        std::thread::spawn(move || {
            use std::sync::atomic::{AtomicBool, Ordering};
            let answered = Arc::new(AtomicBool::new(false));
            let yes = answered.clone();
            let result = shell::delete(&paths, permanent, move || {
                yes.store(true, Ordering::Relaxed);
                post(Reply::Deleting);
            });
            post(Reply::Deleted(result, answered.load(Ordering::Relaxed)))
        });
    }
    fn key(&mut self, p: usize, event: slint::language::KeyEvent) -> bool {
        use slint::platform::Key;
        self.active(p);
        let data = self.data(p);
        let is = |k: Key| event.text == slint::SharedString::from(k);
        let ctrl = event.modifiers.control;
        let shift = event.modifiers.shift;
        let alt = event.modifiers.alt;
        let letter = event.text.to_lowercase();
        if ctrl && shift && !alt && is(Key::F12) {
            self.render_rebuild.request("manual Ctrl+Shift+F12");
            self.message("描画を再初期化します");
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
                // First press: tall panes side by side; again: wide panes stacked; and so on.
                let columns = count == 3 && !(self.config.panes == 3 && self.config.three_columns);
                self.set_layout(count, columns);
                return true;
            }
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
                        .select_all(data.positions.clone());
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
        // Alt+F / E / W / T: the menu bar's access keys.
        if alt && !ctrl && !shift {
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
                    let mut selection = model.selection.borrow_mut();
                    // Leaving "..", a drive or a gap: the range starts at the first entry
                    // in the direction of the move, not where an earlier range started.
                    if shift
                        && special.is_some()
                        && let Some(Slot::Entry(first)) =
                            model.entry_toward(cursor, row).and_then(|r| model.slot(r))
                    {
                        selection.anchor = Some(first);
                    }
                    model.special.set(None);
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
fn paste_job(p: usize, dir: PathBuf, before: Positions) {
    let ole = shell::Apartment::new();
    let result = ole
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|_| run_paste(p, &dir));
    let (targets, result) = match result {
        Ok((targets, outcome)) => (targets, Ok(outcome)),
        Err(e) => (Vec::new(), Err(e)),
    };
    post(Reply::Pasted(p, dir, before, targets, result));
}
fn run_paste(p: usize, dir: &Path) -> Result<(Vec<PathBuf>, PasteOutcome), String> {
    let clip = shell::read_clip()?;
    let moved = clip.moved;
    let done = |aborted| {
        (
            Vec::new(),
            PasteOutcome {
                moved,
                aborted,
                ..Default::default()
            },
        )
    };
    if clip.paths.is_none() {
        // Shell items without paths: the Windows copy engine resolves conflicts itself.
        return shell::paste_shell_items(dir, &clip).map(done);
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
        return shell::duplicate(&paths, dir).map(done);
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
        return Ok((Vec::new(), cancelled));
    };
    // `transfer` verifies the plan against the disk right before it changes anything.
    let shell::Transferred {
        aborted,
        missed,
        kept,
    } = shell::transfer(&plan)?;
    if moved && !aborted {
        plan.remove_emptied();
        if !plan.skipped && !missed {
            shell::finish_cut(&paths);
        }
    }
    let outcome = PasteOutcome {
        moved,
        aborted,
        missed,
        skipped: plan.skipped,
        cancelled: false,
        inside: plan.inside,
        kept,
    };
    Ok((plan.targets, outcome))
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
        ui.set_message("描画を再初期化しました".into());
        ui.set_message_error(false);
        ui.window().request_redraw();
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Must be set before any worker threads start. On Windows ordinary hide/show
    // retains the GL context; this Slint 1.18.1 switch forces suspend/recreation.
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
            data: RefCell::new(Arc::new(Snapshot::default())),
            selection: RefCell::new(Selection::default()),
            special: Default::default(),
            page_start: Cell::new(0),
            page_size: Cell::new(30),
            ext_colors: Default::default(),
            drives: RefCell::new(Arc::new(Vec::new())),
            notify: ModelNotify::default(),
        }),
        worker: Worker::new(p),
        generation: 0,
        navigation: 0,
        pending: None,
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
        finder: None,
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
        agent: Agent {
            session: None,
            run: None,
            id: 0,
            lines: Rc::new(slint::VecModel::default()),
            started: Instant::now(),
            status: String::new(),
            history: Vec::new(),
            recall: None,
            draft: String::new(),
            version: None,
            version_asked: false,
            clock: slint::Timer::default(),
            memory: None,
        },
        drives: Arc::new(Vec::new()),
        menus: ctxmenu::Menus::start(|outcome| {
            post(Reply::Menu(outcome));
        }),
        menu_pane: 0,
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
        previous: 0,
        demo: demo.is_some(),
        props: None,
        props_opened: 0,
    }));
    CONTROLLER.with(|c| *c.borrow_mut() = Some(controller.clone()));
    {
        let c = controller.clone();
        ui.on_navigate(move |p, path| c.borrow_mut().typed_path(p as usize, path.to_string()));
    }
    {
        let c = controller.clone();
        ui.on_command(move |p, command| c.borrow_mut().command(p as usize, command));
    }
    {
        let c = controller.clone();
        ui.on_sort(move |p, column| c.borrow_mut().sort(p as usize, column as usize));
    }
    {
        let c = controller.clone();
        ui.on_crumb(move |p, i| c.borrow_mut().crumb(p as usize, i as usize));
    }
    {
        let c = controller.clone();
        ui.on_place(move |i| c.borrow_mut().place(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_home(move || c.borrow_mut().home());
    }
    {
        let c = controller.clone();
        ui.on_bookmark_open(move |i| c.borrow_mut().open_bookmark(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_drive_open(move |i| {
            let mut controller = c.borrow_mut();
            if let Some(root) = controller
                .drives
                .get(i as usize)
                .map(|drive| drive.root.clone())
            {
                let pane = controller.active;
                controller.open_drive(pane, root);
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_bookmark_add(move || c.borrow_mut().add_bookmark());
    }
    {
        let c = controller.clone();
        // After the menu popup has closed: closing it takes the focus back from the dialog.
        ui.on_bookmark_edit(move |i| {
            let c = c.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                c.borrow_mut().edit_bookmark(i as usize)
            });
        });
    }
    {
        let c = controller.clone();
        ui.on_bookmark_edited(move |i, path, text| {
            c.borrow_mut().bookmark_edited(i as usize, path, &text)
        });
    }
    {
        let c = controller.clone();
        ui.on_bookmark_browse(move |i| c.borrow().bookmark_browse(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_bookmark_delete(move |i| c.borrow_mut().delete_bookmark(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_bookmark_move(move |i, down, follow| {
            c.borrow_mut().move_bookmark(i as usize, down, follow)
        });
    }
    {
        let c = controller.clone();
        ui.on_bookmark_add_current(move || c.borrow_mut().bookmark_add_current());
    }
    {
        let c = controller.clone();
        ui.on_bookmark_done(move |save| c.borrow_mut().bookmark_done(save));
    }
    {
        let c = controller.clone();
        ui.on_open_settings(move || c.borrow_mut().open_settings());
    }
    ui.on_alt_tapped(shell::take_alt_tap);
    {
        let c = controller.clone();
        ui.on_menu_shown(move || {
            if let Ok(c) = c.try_borrow() {
                c.apply_opacity();
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_setting_edited(move |i, text| c.borrow_mut().setting_edited(i as usize, &text));
    }
    {
        let c = controller.clone();
        ui.on_setting_reset(move |i| c.borrow_mut().setting_reset(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_setting_browse(move |i| c.borrow_mut().setting_browse(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_settings_done(move |save| c.borrow_mut().settings_done(save));
    }
    {
        let c = controller.clone();
        ui.on_layout_committed(move || c.borrow_mut().layout_committed());
    }
    {
        let c = controller.clone();
        ui.on_agent_folder_add(move || c.borrow_mut().agent_folder_add());
    }
    {
        let c = controller.clone();
        ui.on_agent_folder_remove(move |i| c.borrow_mut().agent_folder_remove(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_agent_memory_open(move || c.borrow().agent_memory_open());
    }
    {
        let c = controller.clone();
        ui.on_memory_answer(move |code| c.borrow_mut().memory_answer(code));
    }
    {
        let c = controller.clone();
        ui.on_agent_show(move || c.borrow_mut().open_agent());
    }
    {
        let c = controller.clone();
        ui.on_agent_send(move |text| c.borrow_mut().agent_send(&text));
    }
    {
        let c = controller.clone();
        ui.on_agent_cancel(move || c.borrow_mut().agent_cancel());
    }
    {
        let c = controller.clone();
        ui.on_agent_recall(move |older, current| {
            c.borrow_mut().agent_recall(older, &current).into()
        });
    }
    {
        let c = controller.clone();
        ui.on_agent_new(move || c.borrow_mut().agent_new());
    }
    {
        let c = controller.clone();
        ui.on_agent_copy(move || c.borrow().agent_copy());
    }
    {
        let c = controller.clone();
        ui.on_agent_close(move || c.borrow_mut().close_agent());
    }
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
    {
        let c = controller.clone();
        ui.on_color_base(move |i, color| c.borrow_mut().color_base(i as usize, color));
    }
    {
        let c = controller.clone();
        ui.on_color_ext(move |i, exts, color| {
            c.borrow_mut().color_ext(i as usize, exts.as_str(), color)
        });
    }
    {
        let c = controller.clone();
        ui.on_color_ext_delete(move |i| c.borrow_mut().color_ext_delete(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_colors_reset(move || c.borrow_mut().colors_reset());
    }
    {
        let c = controller.clone();
        ui.on_font_set(move |family, size| c.borrow_mut().font_set(family.as_str(), size as f32));
    }
    ui.on_read_color(|text| {
        theme::parse(&text).map_or_else(PickerColor::default, |color| {
            let hsv = color.to_hsva();
            theme::picker_color(color, hsv.hue, hsv.saturation, hsv.value)
        })
    });
    ui.on_make_color(|h, s, v| theme::picker_color(slint::Color::from_hsva(h, s, v, 1.0), h, s, v));
    controller.borrow().apply_appearance();
    {
        let c = controller.clone();
        ui.on_font_filter(move |query, selected| c.borrow().font_filter(&query, &selected));
    }
    ui.on_font_search_text(|text| is_key_text(&text));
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
            if matches!(event, winit::event::WindowEvent::Focused(true)) {
                if let Some(ui) = weak.upgrade() {
                    ui.window()
                        .with_winit_window(|window| window.request_redraw());
                }
                let c = c.clone();
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Some(c) = c.upgrade() {
                        c.borrow_mut().refresh_shown(None);
                    }
                });
            }
            EventResult::Propagate
        });
    }
    {
        let c = controller.clone();
        ui.on_name_validate(move |name| c.borrow().name_error(&name).into());
    }
    {
        let c = controller.clone();
        ui.on_name_done(move |ok, name| c.borrow_mut().name_done(ok, name.to_string()));
    }
    {
        let c = controller.clone();
        ui.on_menu_command(move |command| {
            let mut c = c.borrow_mut();
            let p = c.active;
            match command {
                0 => c.open_name(p, NameKind::NewFile),
                1 => c.open_name(p, NameKind::NewFolder),
                2 => c.toggle_hidden(p),
                3 => c.copy(p, false),
                4 => c.paste(p),
                5 => c.delete(p, false),
                6 => c.copy_text(p, false),
                7 => c.copy_text(p, true),
                8 => c.select_same_extension(p),
                9 => c.toggle_attributes(),
                20..=24 => c.toggle_column(command as usize - 20),
                10 => c.set_layout(2, false),
                11 => c.set_layout(3, false),
                12 => c.set_layout(4, false),
                13 => c.set_layout(3, true),
                30 => c.open_find(p, 1),
                31 => c.find_next(p, true),
                32 => c.open_find(p, 2),
                34 => c.open_find(p, 3),
                40 => c.toggle_compare(),
                41 => c.open_terminal(p),
                42 => c.properties(p),
                43 => c.open_explorer(p),
                44 => c.windows_properties(p),
                // Virtual, so Explorer shows it.
                45 => {
                    std::thread::spawn(|| {
                        post(Reply::Opened(shell::explore(Path::new(
                            "shell:RecycleBinFolder",
                        ))))
                    });
                }
                _ => {}
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_find_edited(move |text| c.borrow_mut().find_edited(&text));
    }
    {
        let c = controller.clone();
        ui.on_find_done(move |ok, text| c.borrow_mut().find_done(ok, &text));
    }
    {
        let c = controller.clone();
        ui.on_find_next(move |forward| c.borrow_mut().find_next_typing(forward));
    }
    {
        let c = controller.clone();
        ui.on_page_resized(move |p, size| {
            c.borrow_mut()
                .page_resized(p as usize, size.max(1) as usize)
        });
    }
    {
        let c = controller.clone();
        ui.on_page_step(move |p, forward, ctrl| {
            c.borrow_mut().page_step(p as usize, forward, ctrl)
        });
    }
    {
        let c = controller.clone();
        ui.on_copy_path(move |p| c.borrow_mut().copy_path(p as usize));
    }
    {
        let c = controller.clone();
        ui.on_blank_menu(move |p, extended| c.borrow_mut().blank_menu(p as usize, extended));
    }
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
    {
        let c = controller.clone();
        ui.on_pointer(move |p, index, ctrl, shift, kind| {
            c.borrow_mut()
                .pointer(p as usize, index as usize, ctrl, shift, kind)
        });
    }
    {
        let c = controller.clone();
        ui.on_key_event(move |p, event| c.borrow_mut().key(p as usize, event));
    }
    {
        let c = controller.clone();
        ui.on_blank(move |p| {
            let mut c = c.borrow_mut();
            c.active(p as usize);
            c.panes[p as usize].model.selection.borrow_mut().clear();
            c.repaint(p as usize);
        });
    }
    {
        let c = controller.clone();
        ui.on_props_close(move || c.borrow_mut().close_props());
    }
    {
        let c = controller.clone();
        ui.on_props_copy(move || c.borrow_mut().props_copy());
    }
    {
        let c = controller.clone();
        ui.on_props_copy_path(move || c.borrow().props_copy_path());
    }
    {
        let c = controller.clone();
        ui.on_props_hash_key(move || c.borrow_mut().props_hash_key());
    }
    {
        let c = controller.clone();
        ui.on_props_windows(move || c.borrow_mut().props_windows());
    }
    {
        let c = controller.clone();
        ui.on_ask_answer(move |code, name, all| c.borrow_mut().answer(code, name.to_string(), all));
    }
    {
        let c = controller.clone();
        ui.on_ask_validate(move |name| c.borrow().validate(&name).into());
    }
    {
        let c = controller.clone();
        ui.window().on_close_requested(move || {
            if let Ok(mut c) = c.try_borrow_mut() {
                // A hash in progress stops reading the file.
                c.close_props();
                c.remember_window();
                // The folders last shown on each drive change all the time; written once here.
                c.save_config();
            }
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
    }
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
        std::thread::spawn(move || {
            // Before this check existed the file was trusted as it was: so it is, once.
            if let (Ok(text), false) = (agent::read_memory(&memory), known) {
                post(Reply::MemoryBaseline(text));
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
            let finder = finder::Finder::start(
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
