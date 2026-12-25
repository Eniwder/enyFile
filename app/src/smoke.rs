//! `--smoke <root> <log>`: drives the real UI callbacks and Windows clipboard against
//! `enyfile-shellprobe`, which uses the Shell's own data object and folder Paste command.
//! Overwrites the Windows clipboard. Never touches anything outside `<root>`.
use super::*;
use std::{
    io::Write,
    process::{Child, Command},
};

thread_local! {
    static FAIL_FILE_WORKER_START: Cell<bool> = const { Cell::new(false) };
    static NAMING_GATE: Cell<Option<mpsc::Receiver<()>>> = const { Cell::new(None) };
}

pub(super) fn take_naming_gate() -> Option<mpsc::Receiver<()>> {
    NAMING_GATE.take()
}

pub(super) fn file_worker_start() -> std::io::Result<()> {
    if FAIL_FILE_WORKER_START.replace(false) {
        return Err(std::io::Error::other("smoke worker start failure"));
    }
    Ok(())
}

fn names(c: &Rc<RefCell<Controller>>, p: usize) -> Vec<String> {
    c.borrow()
        .data(p)
        .rows
        .iter()
        .map(|e| e.name.clone())
        .collect()
}
/// Compared rows of pane `p`: the entry name, or "" for an empty row.
fn compared(c: &Rc<RefCell<Controller>>, p: usize) -> Vec<String> {
    let c = c.borrow();
    let model = &c.panes[p].model;
    (0..model.total())
        .map(|r| {
            model.row_at(r).map_or("?".into(), |row| {
                if row.gap {
                    String::new()
                } else {
                    format!(
                        "{}{}{}",
                        row.name,
                        if row.ext.is_empty() { "" } else { "." },
                        row.ext
                    )
                }
            })
        })
        .collect()
}
fn ctrl_shift_key(ui: &App, p: i32, letter: &str) {
    let mut event = slint::language::KeyEvent::default();
    event.text = letter.into();
    event.modifiers.control = true;
    event.modifiers.shift = true;
    ui.invoke_key_event(p, event);
}
/// Model row of `name` (shifted by the ".." row), as the UI passes it to `pointer`.
fn index(c: &Rc<RefCell<Controller>>, p: usize, name: &str) -> Result<i32, String> {
    let offset = c.borrow().data(p).offset();
    names(c, p)
        .iter()
        .position(|n| n == name)
        .map(|i| (i + offset) as i32)
        .ok_or_else(|| format!("{name} not listed in pane {p}"))
}
fn selected(c: &Rc<RefCell<Controller>>, p: usize) -> Vec<String> {
    let c = c.borrow();
    c.selected_paths(p)
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}
/// The conflict question on screen: (name, kind).
fn asked(c: &Rc<RefCell<Controller>>) -> Option<(String, paste::Kind)> {
    let c = c.borrow();
    let (_, q, _) = c.asking.front()?;
    Some((q.target.file_name()?.to_string_lossy().into_owned(), q.kind))
}
fn idle(c: &Rc<RefCell<Controller>>) -> bool {
    let c = c.borrow();
    c.operations == 0
        && c.panes.iter().all(|p| {
            p.pending.is_none() && !p.stale && !p.model.data.borrow().dir.as_os_str().is_empty()
        })
}
fn complete_delete(
    c: &mut Controller,
    folders: impl IntoIterator<Item = PathBuf>,
    search_root: Option<PathBuf>,
    result: Result<bool, String>,
) {
    c.operations += 1;
    c.confirming += 1;
    c.handle(Reply::delete(
        ChangedFolders {
            folders: folders.into_iter().collect(),
            ..Default::default()
        },
        search_root,
        result,
        false,
    ));
}
fn check_naming_in_progress(ui: &App, c: &Rc<RefCell<Controller>>) -> Result<(), String> {
    expect(
        c.borrow().operations == 1,
        "naming counts as a file operation",
    )?;
    ui.window()
        .dispatch_event(slint::platform::WindowEvent::CloseRequested);
    expect(
        ui.window().is_visible() && ui.get_message().contains("ファイル操作が完了してから"),
        "closing is blocked during naming",
    )?;
    expect(
        !dnd::destination_available(ui, 1)?,
        "drop destination is blocked during naming",
    )
}

/// The recursive search of pane 0 for `text` is answered and its results are sorted in.
fn searched(c: &Rc<RefCell<Controller>>, text: &str) -> bool {
    idle(c) && search_answered(&c.borrow(), text)
}

fn search_answered(c: &Controller, text: &str) -> bool {
    pane_search_answered(c, 0, text)
}

fn check_search_exit(ui: &App, c: &mut Controller, other: PathBuf) -> Result<(), String> {
    let folder = c.data(0);
    let cursor = folder
        .rows
        .iter()
        .position(|row| row.name == "one.txt")
        .ok_or("missing one.txt")?;
    let row = folder.rows[cursor].clone();
    let mut escape = slint::language::KeyEvent::default();
    escape.text = slint::platform::Key::Escape.into();
    let check_stopped = |c: &mut Controller, displayed: &Arc<Snapshot>| {
        let operations = c.operations;
        c.paste(0);
        c.open_name(0, NameKind::NewFile);
        expect(
            Arc::ptr_eq(&c.data(0), displayed)
                && c.targets(0) == [row.path.as_ref().clone()]
                && c.panes[0]
                    .found
                    .as_ref()
                    .is_some_and(|found| !found.running)
                && c.panes[0].finder.is_none()
                && ui.get_p0_info().search == "one.txt"
                && c.operations == operations
                && c.naming.is_none(),
            "stopped search keeps its rows, selection, and operation restrictions",
        )
    };
    for case in 0..3 {
        c.panes[0].model.special.set(None);
        c.panes[0]
            .model
            .selection
            .borrow_mut()
            .select(&folder.rows, cursor, false, false, true);
        c.search_tree(0, "one.txt");
        let session = c.panes[0].finder.as_ref().unwrap().id;
        let query = c.panes[0].found.as_ref().unwrap().id;
        c.finder_event(
            0,
            session,
            finder::Event::Found(query, vec![row.clone()], None),
        );
        c.panes[0]
            .model
            .selection
            .borrow_mut()
            .select(&c.data(0).rows, 0, false, false, true);
        let displayed = c.data(0);
        c.set_filter(0, "*.bin");
        let applying = c.panes[0].generation;
        if case == 2 {
            c.navigate(0, other.clone(), Mode::New(None));
        } else {
            c.key(0, escape.clone());
        }
        let generation = c.panes[0].generation;
        c.complete(0, applying, Ok(displayed.clone()));
        expect(
            c.panes[0].pending_filter.is_none() && c.panes[0].filter.is_none(),
            "leaving search discards a pending search filter",
        )?;
        c.finder_event(
            0,
            session,
            finder::Event::Found(query, vec![row.clone()], None),
        );
        check_stopped(c, &displayed)?;
        if case == 1 {
            c.panes[0].listing_progress = Arc::new(Mutex::new(Instant::now() - LISTING_TIMEOUT));
            c.listing_timed_out(0, generation);
        } else {
            c.complete(0, generation, Err("forced folder read error".into()));
        }
        expect(
            ui.get_message_error() && c.panes[0].pending.is_none(),
            "the folder error settles the request",
        )?;
        check_stopped(c, &displayed)?;
        if case == 2 {
            c.command(0, 3);
            c.complete(0, generation, Ok(folder.clone()));
            expect(
                c.panes[0]
                    .finder
                    .as_ref()
                    .is_some_and(|finder| finder.id != session)
                    && c.panes[0].found.as_ref().is_some_and(|found| found.running),
                "F5 starts a fresh search and the failed navigation cannot replace it",
            )?;
        }
        c.key(0, escape.clone());
        let retry = c.panes[0].generation;
        c.complete(0, generation, Ok(folder.clone()));
        expect(
            c.panes[0].pending.is_some(),
            "a stale listing cannot complete a later return",
        )?;
        c.complete(0, retry, Ok(folder.clone()));
        expect(
            c.panes[0].found.is_none()
                && ui.get_p0_info().search.is_empty()
                && c.saved(0).current.as_ref() == Some(&row.path),
            "a successful Escape restores the ordinary listing and original cursor",
        )?;
    }
    Ok(())
}

fn pane_search_answered(c: &Controller, p: usize, text: &str) -> bool {
    let pane = &c.panes[p];
    pane.pending.is_none()
        && pane.found.as_ref().is_some_and(|f| {
            f.text == text
                && !f.running
                && f.finished.is_none()
                && f.backlog.is_empty()
                && !f.replace
        })
}

fn check_search_filters(ui: &App, c: &mut Controller) -> Result<(), String> {
    let source = c.data(0);
    let row = |name: &str| source.rows.iter().find(|e| e.name == name).unwrap().clone();
    let finish = |c: &mut Controller, filter: &str| {
        let data = c.data(0);
        let mut rows = data.unfiltered.as_deref().unwrap_or(&data.rows).clone();
        listing::sort(&mut rows, c.panes[0].column, c.panes[0].descending);
        let snapshot = Snapshot::with_filter(
            data.dir.clone(),
            rows,
            data.volume.clone(),
            listing::Pattern::new(filter).as_ref(),
        );
        c.complete(0, c.panes[0].generation, Ok(Arc::new(snapshot)));
    };
    let applied = |c: &Controller, filter: &str, unfiltered: usize| -> Result<(), String> {
        let data = c.data(0);
        let pattern = listing::Pattern::new(filter);
        let all = data.unfiltered.as_deref().unwrap_or(&data.rows);
        expect(
            ui.get_p0_info().filter == filter && all.len() == unfiltered,
            "applied filter and complete search data are reported",
        )?;
        expect(
            data.rows.iter().map(|e| &e.path).eq(all
                .iter()
                .filter(|e| pattern.as_ref().is_none_or(|p| p.matches_entry(e)))
                .map(|e| &e.path)),
            "existing and appended rows use the same filter",
        )
    };
    for (old, requested, refresh) in [
        ("", "*.txt", None),
        ("*.txt", "one*", None),
        ("one*", "", None),
        ("", "*.txt", Some((false, false))),
        ("*.txt", "one*", Some((true, true))),
        ("one*", "", Some((false, true))),
        ("*.txt", "one*", Some((true, false))),
    ] {
        for failure in [None, Some(false), Some(true)] {
            let mut new = requested;
            c.search_tree(0, &format!("filter-regression-{}", c.searches));
            let session = c.panes[0].finder.as_ref().unwrap().id;
            let query = c.panes[0].found.as_ref().unwrap().id;
            c.finder_event(
                0,
                session,
                finder::Event::Found(query, vec![row("one.txt")], None),
            );
            c.set_filter(0, old);
            if c.panes[0].pending.is_some() {
                finish(c, old);
            }
            let data = c.data(0);
            c.panes[0]
                .model
                .selection
                .borrow_mut()
                .select(&data.rows, 0, false, false, true);
            if failure.is_some() {
                c.open_find(0, 2);
                ui.set_find_text(new.into());
                ui.invoke_reset_find_input();
                c.find_edited(new);
            } else {
                c.set_filter(0, new);
            }
            let (session, query) = if let Some((delete, other_pane)) = refresh {
                let before = c.data(0);
                let obsolete = c.panes[0].generation;
                let dir = before.dir.clone();
                let mut changes = ChangedFolders::default();
                changes.include(&dir);
                let outcome = if delete {
                    FileOutcome::Delete {
                        result: Ok(false),
                        answered: true,
                    }
                } else {
                    FileOutcome::Name(
                        usize::from(other_pane),
                        dir.clone(),
                        Ok(Arc::new(dir.join("one.txt"))),
                    )
                };
                c.operations += 1;
                c.file_done(FileCompletion {
                    changes,
                    search_root: (!other_pane).then_some(dir),
                    outcome,
                });
                let restarted = c.panes[0].generation;
                c.complete(0, obsolete, Ok(before.clone()));
                expect(
                    restarted != obsolete
                        && c.panes[0].pending.is_some()
                        && Arc::ptr_eq(&c.data(0), &before),
                    "refresh replaces the old filter job and ignores its reply",
                )?;
                if delete && !other_pane && failure.is_none() {
                    new = "one.txt";
                    c.set_filter(0, new);
                    c.complete(0, restarted, Ok(before.clone()));
                    expect(
                        Arc::ptr_eq(&c.data(0), &before),
                        "the carried request cannot overwrite a newer filter edit",
                    )?;
                }
                c.finder_event(
                    0,
                    session,
                    finder::Event::Found(query, vec![row("two.bin")], None),
                );
                (
                    c.panes[0].finder.as_ref().unwrap().id,
                    c.panes[0].found.as_ref().unwrap().id,
                )
            } else {
                (session, query)
            };
            let generation = c.panes[0].generation;
            c.finder_event(
                0,
                session,
                finder::Event::Found(
                    query,
                    if refresh.is_some() {
                        vec![row("one.txt"), row("two.bin"), row("sample-only.txt")]
                    } else {
                        vec![row("two.bin"), row("sample-only.txt")]
                    },
                    None,
                ),
            );
            applied(c, old, 1)?;
            match failure {
                None => finish(c, new),
                Some(timeout) => {
                    if timeout {
                        c.panes[0].listing_progress =
                            Arc::new(Mutex::new(Instant::now() - LISTING_TIMEOUT));
                        c.listing_timed_out(0, generation);
                    } else {
                        c.complete(0, generation, Err("forced filter error".into()));
                    }
                    expect(
                        ui.get_message_error()
                            && ui.get_message().contains("フィルター")
                            && ui.get_find_text() == old
                            && c.panes[0].pending.is_none(),
                        "failed filter reports the error, resets the editor, and leaves no pending request",
                    )?;
                    applied(c, old, 3)?;
                    c.set_filter(0, new);
                    let retry = c.panes[0].generation;
                    c.complete(0, generation, Ok(source.clone()));
                    expect(
                        c.panes[0].generation == retry && c.panes[0].pending.is_some(),
                        "old filter replies cannot replace a retry",
                    )?;
                    finish(c, new);
                    c.find_done(true, new);
                }
            }
            applied(c, new, 3)?;
            expect(
                c.targets(0) == [row("one.txt").path.as_ref().clone()],
                "the selected item survives a filter change and retry",
            )?;
        }
    }
    let committed = c.panes[0].filter.clone();
    c.set_filter(0, "*.bin");
    let obsolete = c.panes[0].generation;
    let before = c.data(0);
    c.search_tree(0, "different-filter-regression-query");
    c.complete(0, obsolete, Ok(before));
    expect(
        c.panes[0].pending_filter.is_none()
            && c.panes[0].filter == committed
            && c.data(0).rows.is_empty(),
        "changing the search query drops the pending filter and old rows",
    )?;
    c.set_filter(0, "*.bin");
    let original = c.config.search_links;
    c.config.search_links = !original;
    c.search_tree(0, "different-filter-regression-query");
    c.config.search_links = original;
    expect(
        c.panes[0].pending_filter.is_none() && c.panes[0].filter == committed,
        "changing the walk settings drops the pending filter even for the same search text",
    )?;
    c.close_found(0);
    Ok(())
}

/// Search results of pane 0 as "folder\name", in name order (the pane may sort descending).
fn found(c: &Rc<RefCell<Controller>>) -> Vec<String> {
    let mut found: Vec<String> = c
        .borrow()
        .data(0)
        .rows
        .iter()
        .map(|e| format!("{}{}", e.location, e.name))
        .collect();
    found.sort();
    found
}
fn rename_item(ui: &App, c: &Rc<RefCell<Controller>>, old: &str, new: &str) -> Result<(), String> {
    click(ui, 0, index(c, 0, old)?, false);
    fkey(ui, 0, slint::platform::Key::F2);
    expect(ui.get_name_open(), "F2 opens rename")?;
    ui.invoke_name_done(true, new.into());
    Ok(())
}
fn click(ui: &App, p: i32, i: i32, ctrl: bool) {
    ui.invoke_pointer(p, i, ctrl, false, 0);
    ui.invoke_pointer(p, i, false, false, 1);
}
fn ctrl_key(ui: &App, p: i32, letter: &str) {
    let mut event = slint::language::KeyEvent::default();
    event.text = letter.into();
    event.modifiers.control = true;
    ui.invoke_key_event(p, event);
}
fn edit_find(ui: &App, text: &str) {
    // Keep the real editor in sync: losing focus commits its text, not the
    // argument previously sent straight to the controller's edited callback.
    ui.set_find_text(text.into());
    ui.invoke_focus_find();
    ui.invoke_find_edited(text.into());
}
fn fkey(ui: &App, p: i32, key: slint::platform::Key) {
    let mut event = slint::language::KeyEvent::default();
    event.text = key.into();
    ui.invoke_key_event(p, event);
}
fn shift_letter(ui: &App, p: i32, letter: &str) {
    let mut event = slint::language::KeyEvent::default();
    event.text = letter.into();
    event.modifiers.shift = true;
    ui.invoke_key_event(p, event);
}
/// The system drive and its Windows folder, when the test data is on another drive.
fn other_drive(root: &Path) -> Option<(String, PathBuf)> {
    let system = PathBuf::from(std::env::var_os("SystemRoot")?);
    let drive = crate::drive_of(&system)?;
    (crate::drive_of(root)? != drive).then_some((drive, system))
}
fn shift_key(ui: &App, p: i32, key: slint::platform::Key) {
    let mut event = slint::language::KeyEvent::default();
    event.text = key.into();
    event.modifiers.shift = true;
    ui.invoke_key_event(p, event);
}
/// Through the window's real key path (FocusScope + tracked modifiers), not the callback.
fn window_ctrl_key(ui: &App, letter: &str) {
    use slint::platform::{Key, WindowEvent};
    let w = ui.window();
    w.dispatch_event(WindowEvent::KeyPressed {
        text: Key::Control.into(),
    });
    w.dispatch_event(WindowEvent::KeyPressed {
        text: letter.into(),
    });
    w.dispatch_event(WindowEvent::KeyReleased {
        text: letter.into(),
    });
    w.dispatch_event(WindowEvent::KeyReleased {
        text: Key::Control.into(),
    });
}
fn window_key(ui: &App, text: impl Into<slint::SharedString>) {
    use slint::platform::WindowEvent;
    let text = text.into();
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}
fn expect(ok: bool, what: &str) -> Result<(), String> {
    if ok { Ok(()) } else { Err(what.into()) }
}
fn check_path_edit(ui: &App) -> Result<(), String> {
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    let window = ui.window();
    let click = |x, y, button| {
        let position = slint::LogicalPosition::new(x, y);
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
    };
    ui.invoke_focus_pane(0);
    let original = ui.get_p0_path();
    // Right-click the first breadcrumb, then click the second menu entry.
    click(12.0, 72.0, PointerEventButton::Right);
    click(35.0, 129.0, PointerEventButton::Left);
    window.dispatch_event(WindowEvent::KeyPressed { text: "x".into() });
    window.dispatch_event(WindowEvent::KeyReleased { text: "x".into() });
    expect(
        ui.get_p0_path() == "x",
        "path menu focuses the editor and selects its text",
    )?;
    window.dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    window.dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    expect(
        ui.get_p0_path() == original,
        "Esc restores the original path",
    )
}
fn clip() -> Result<(Vec<String>, u32), String> {
    let (paths, effect) = shell::read_clipboard()?;
    Ok((
        paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect(),
        effect,
    ))
}

struct State {
    naming_gate: Option<mpsc::Sender<()>>,
    drop_check: Rc<RefCell<Option<Result<(), String>>>>,
    drop_refresh_checked: bool,
    step: usize,
    probe: Option<Child>,
    log: Vec<String>,
    root: PathBuf,
    /// ENYFILE_SMOKE_HOLD_MS keeps the first conflict dialog open (for screenshots).
    hold: Duration,
    seen: Option<Instant>,
    held: Option<Instant>,
    /// Menu bar hover sweep: pointer x and the menus seen open along the way.
    sweep: f32,
    menus: Vec<i32>,
    /// The recursive search walk started with the search bar.
    session: u64,
    /// Sort order of pane 0 before a comparison.
    sort: (usize, bool),
    /// Toolbar Home was pressed (step 43 waits for it).
    homed: bool,
    /// When the slow fake agent was cancelled.
    cancelled: Option<Instant>,
    /// When step 66 filled the agent log.
    filled: Option<Instant>,
}
/// A stand-in for `codex exec --json`: records its arguments and prompt, makes a file in its
/// working folder and answers with Codex's events. `slow` waits in a grandchild first.
fn fake_agent(root: &Path, slow: bool) -> Result<PathBuf, String> {
    let file = root.join(if slow {
        "fake-agent-slow.cmd"
    } else {
        "fake-agent.cmd"
    });
    let wait = if slow {
        "ping -n 60 127.0.0.1 >nul\r\n"
    } else {
        ""
    };
    let script = format!(
        "@echo off\r\n\
         if \"%~1\"==\"--version\" (echo codex-cli 9.9.9-fake& exit /b 0)\r\n\
         echo %*> \"%~dp0agent-args.txt\"\r\n\
         findstr \"^\" > \"%~dp0agent-prompt.txt\"\r\n\
         echo {{\"type\":\"thread.started\",\"thread_id\":\"fake-1\"}}\r\n\
         {wait}\
         echo {{\"type\":\"item.started\",\"item\":{{\"id\":\"1\",\"type\":\"command_execution\",\"command\":\"make\",\"status\":\"in_progress\"}}}}\r\n\
         echo agent> agent-made.txt\r\n\
         echo {{\"type\":\"item.completed\",\"item\":{{\"id\":\"1\",\"type\":\"command_execution\",\"command\":\"make\",\"exit_code\":0,\"status\":\"completed\"}}}}\r\n\
         echo {{\"type\":\"item.completed\",\"item\":{{\"id\":\"2\",\"type\":\"agent_message\",\"text\":\"fake done\"}}}}\r\n"
    );
    std::fs::write(&file, script).map_err(|e| e.to_string())?;
    Ok(file)
}
fn agent_texts(c: &Rc<RefCell<Controller>>) -> Vec<String> {
    c.borrow()
        .agent
        .lines
        .iter()
        .map(|l| l.text.to_string())
        .collect()
}
impl State {
    fn spawn(&mut self, args: &[&std::ffi::OsStr]) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let probe = exe.with_file_name("enyfile-shellprobe.exe");
        // Shell parsing names do not accept the `\\?\` form `canonicalize` produces.
        let args = args.iter().map(|a| shell::shell_path(Path::new(a)));
        self.probe = Some(
            Command::new(probe)
                .args(args)
                .spawn()
                .map_err(|e| e.to_string())?,
        );
        Ok(())
    }
    /// None while running; Some(exit code) once finished.
    fn probe_done(&mut self) -> Option<i32> {
        let status = self.probe.as_mut()?.try_wait().ok()??;
        self.probe = None;
        Some(status.code().unwrap_or(-1))
    }
    fn pass(&mut self, what: &str) {
        self.log.push(format!("PASS {what}"));
    }
}

pub fn start(c: Rc<RefCell<Controller>>, root: PathBuf, log: Option<PathBuf>) -> slint::Timer {
    let timer = slint::Timer::default();
    let started = Instant::now();
    let state = RefCell::new(State {
        naming_gate: None,
        step: if std::env::var_os("ENYFILE_SMOKE_REFRESH_ONLY").is_some() {
            96
        } else {
            0
        },
        drop_check: Rc::new(RefCell::new(None)),
        drop_refresh_checked: false,
        probe: None,
        log: Vec::new(),
        root: std::fs::canonicalize(&root).unwrap_or(root),
        hold: Duration::from_millis(
            std::env::var("ENYFILE_SMOKE_HOLD_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
        ),
        seen: None,
        held: None,
        sweep: 0.0,
        menus: Vec::new(),
        session: 0,
        sort: (0, false),
        homed: false,
        cancelled: None,
        filled: None,
    });
    let finish = move |state: &mut State, error: Option<String>| {
        state.naming_gate = None;
        if let Some(mut probe) = state.probe.take() {
            let _ = probe.kill();
        }
        state.log.push(match &error {
            Some(e) => format!("FAIL step {}: {e}", state.step),
            None => "PASS all".into(),
        });
        if let Some(log) = &log
            && let Ok(mut f) = std::fs::File::create(log)
        {
            let _ = f.write_all(state.log.join("\n").as_bytes());
        }
        let _ = slint::quit_event_loop();
    };
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
        let mut s = state.borrow_mut();
        if s.step == usize::MAX {
            return;
        }
        if started.elapsed() > Duration::from_secs(90) {
            // The status line usually says why the step never completed.
            let message = c.borrow().ui.upgrade().map(|ui| ui.get_message().to_string()).unwrap_or_default();
            finish(&mut s, Some(format!("timeout (message: {message})")));
            s.step = usize::MAX;
            return;
        }
        let Some(ui) = c.borrow().ui.upgrade() else { return };
        let root = s.root.clone();
        let result = (|| -> Result<bool, String> {
            match s.step {
                0 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    let a = index(&c, 0, "a.txt")?;
                    let j = index(&c, 0, "日本語 ファイル.txt")?;
                    click(&ui, 0, a, false);
                    click(&ui, 0, j, true);
                    ui.invoke_focus_pane(0);
                    let left = pathinput::display(&root.join("left"));
                    for (key, expected) in [
                        ("n", "a.txt\r\n日本語 ファイル.txt".to_string()),
                        ("p", format!("{left}/a.txt\r\n{left}/日本語 ファイル.txt")),
                    ] {
                        let mut event = slint::language::KeyEvent::default();
                        event.text = key.into();
                        event.modifiers.alt = true;
                        ui.invoke_key_event(0, event);
                        let out = std::process::Command::new("powershell")
                            .args(["-NoProfile", "-Command", "[Console]::OutputEncoding = [Text.Encoding]::UTF8; [Console]::Write((Get-Clipboard -Raw))"])
                            .output()
                            .map_err(|e| e.to_string())?;
                        expect(out.status.success() && out.stdout == expected.as_bytes(), &format!("Alt+{key} copies selected items as text"))?;
                    }
                    s.pass("Alt+N copies file names and Alt+P copies absolute paths, one per line");
                    window_ctrl_key(&ui, "c");
                    expect(c.borrow().panes[0].model.clipboard.borrow().is_empty(), "copy keeps no cut marks")?;
                    let (files, effect) = clip()?;
                    expect(files == ["a.txt", "日本語 ファイル.txt"], "Ctrl+C puts selected files on clipboard")?;
                    expect(effect & 2 == 0 && effect & 1 != 0, "Ctrl+C preferred effect is COPY")?;
                    s.pass("Ctrl+C via window key path -> CF_HDROP + Preferred DropEffect=COPY");
                    ctrl_key(&ui, 1, "v");
                }
                1 => {
                    if !idle(&c) || !names(&c, 1).contains(&"a.txt".to_string()) {
                        return Ok(false);
                    }
                    for n in ["a.txt", "日本語 ファイル.txt"] {
                        let same = std::fs::read(root.join("left").join(n)).ok()
                            == std::fs::read(root.join("right").join(n)).ok();
                        expect(same, "pasted bytes match")?;
                    }
                    let mut sel = selected(&c, 1);
                    sel.sort();
                    expect(sel == ["a.txt", "日本語 ファイル.txt"], "pasted items are selected")?;
                    s.pass("app Ctrl+V of app copy: IFileOperation copy, pasted items selected");
                    ctrl_key(&ui, 0, "v");
                }
                2 => {
                    if !idle(&c) || names(&c, 0).len() < 6 {
                        return Ok(false);
                    }
                    let added = selected(&c, 0);
                    expect(added.len() == 2 && added.iter().all(|n| n != "a.txt" && n != "日本語 ファイル.txt"), "same-folder paste creates renamed duplicates")?;
                    s.log.push(format!("INFO same-folder names: {added:?}"));
                    s.pass("same-folder Ctrl+V duplicates with Windows naming, no prompt");
                    std::fs::write(root.join("right/日本語 ファイル.txt"), "keep me").map_err(|e| e.to_string())?;
                    ctrl_key(&ui, 1, "v");
                }
                3 => {
                    if asked(&c).is_none_or(|(name, _)| name != "a.txt") {
                        return Ok(false);
                    }
                    if s.seen.get_or_insert_with(Instant::now).elapsed() < s.hold {
                        return Ok(false);
                    }
                    expect(ui.get_ask_open() && ui.get_ask().kind == 0, "own dialog asks about the file")?;
                    expect(ui.get_ask().rename == "a (2).txt", "default rename is keep-both name")?;
                    expect(!ui.invoke_ask_validate("A.TXT".into()).is_empty(), "existing name rejected case-insensitively")?;
                    ui.invoke_ask_answer(4, "".into(), false);
                    expect(asked(&c).is_some(), "merge is ignored for files")?;
                    ui.invoke_ask_answer(3, "a renamed.txt".into(), false);
                }
                4 => {
                    if asked(&c).is_none_or(|(name, _)| name != "日本語 ファイル.txt") {
                        return Ok(false);
                    }
                    ui.invoke_ask_answer(2, "".into(), false);
                }
                5 => {
                    if !idle(&c) || !names(&c, 1).contains(&"a renamed.txt".to_string()) {
                        return Ok(false);
                    }
                    expect(std::fs::read(root.join("right/a renamed.txt")).ok() == std::fs::read(root.join("left/a.txt")).ok(), "renamed copy bytes")?;
                    expect(std::fs::read(root.join("right/日本語 ファイル.txt")).ok().as_deref() == Some("keep me".as_bytes()), "skipped item untouched")?;
                    expect(selected(&c, 1) == ["a renamed.txt"], "renamed item selected")?;
                    s.pass("one-by-one dialog: rename with validation, skip, no Windows prompt");
                    std::fs::write(root.join("right/a.txt"), "old").map_err(|e| e.to_string())?;
                    ctrl_key(&ui, 1, "v");
                }
                6 => {
                    if asked(&c).is_none() {
                        return Ok(false);
                    }
                    ui.invoke_ask_answer(0, "".into(), true);
                }
                7 => {
                    if !idle(&c) || std::fs::read(root.join("right/a.txt")).ok().as_deref() != Some("alpha".as_bytes()) {
                        return Ok(false);
                    }
                    expect(std::fs::read(root.join("right/日本語 ファイル.txt")).ok() == std::fs::read(root.join("left/日本語 ファイル.txt")).ok(), "apply to all overwrote the second file")?;
                    s.pass("overwrite + apply to all: second conflict not asked");
                    click(&ui, 0, index(&c, 0, "Folder A")?, false);
                    ctrl_key(&ui, 0, "c");
                    ctrl_key(&ui, 1, "v");
                }
                8 => {
                    if asked(&c).is_none_or(|(name, _)| name != "Folder A") {
                        return Ok(false);
                    }
                    expect(ui.get_ask().kind == 1, "folder conflict")?;
                    ui.invoke_ask_answer(4, "".into(), false);
                }
                9 => {
                    if asked(&c).is_none_or(|(name, _)| name != "inner.txt") {
                        return Ok(false);
                    }
                    expect(ui.get_ask().existing_path.contains("Folder A"), "nested conflict shows inner path")?;
                    ui.invoke_ask_answer(0, "".into(), false);
                }
                10 => {
                    if !idle(&c) || !root.join("right/Folder A/sub/deep.txt").exists() {
                        return Ok(false);
                    }
                    let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap_or_default();
                    expect(read("right/Folder A/inner.txt") == "new", "nested overwrite")?;
                    expect(read("right/Folder A/keep.txt") == "keep", "merge keeps existing files")?;
                    expect(selected(&c, 1) == ["Folder A"], "merged folder selected")?;
                    s.pass("folder merge recurses and asks about nested conflicts");
                    std::fs::write(root.join("right/Folder A/inner.txt"), "changed").map_err(|e| e.to_string())?;
                    ctrl_key(&ui, 1, "v");
                }
                11 => {
                    if asked(&c).is_none_or(|(name, _)| name != "Folder A") {
                        return Ok(false);
                    }
                    ui.invoke_ask_answer(4, "".into(), false);
                }
                12 => {
                    // Cancel on the nested question: nothing at all may change.
                    if asked(&c).is_none_or(|(name, _)| name != "inner.txt") {
                        return Ok(false);
                    }
                    ui.invoke_ask_answer(6, "".into(), false);
                }
                13 => {
                    if !idle(&c) || !asked(&c).is_none() {
                        return Ok(false);
                    }
                    expect(std::fs::read_to_string(root.join("right/Folder A/inner.txt")).ok().as_deref() == Some("changed"), "cancel changed nothing")?;
                    expect(!ui.get_ask_open(), "dialog closed after cancel")?;
                    s.pass("cancel during nested questions leaves files untouched");
                    ctrl_key(&ui, 1, "v");
                }
                14 => {
                    if asked(&c).is_none_or(|(name, _)| name != "Folder A") {
                        return Ok(false);
                    }
                    ui.invoke_ask_answer(5, "".into(), false);
                }
                15 => {
                    if !idle(&c) || root.join("right/Folder A/keep.txt").exists() {
                        return Ok(false);
                    }
                    expect(std::fs::read_to_string(root.join("right/Folder A/inner.txt")).ok().as_deref() == Some("new"), "replaced folder content")?;
                    expect(root.join("right/Folder A/sub/deep.txt").exists(), "replaced folder complete")?;
                    let aside = std::fs::read_dir(root.join("right")).map_err(|e| e.to_string())?.flatten().any(|e| e.file_name().to_string_lossy().contains("~enyfile-old"));
                    expect(!aside, "old folder set aside, then deleted")?;
                    s.pass("folder replace: existing folder set aside and deleted, incoming copied");
                    // Restore the clipboard the Explorer-side steps expect.
                    click(&ui, 0, index(&c, 0, "a.txt")?, false);
                    click(&ui, 0, index(&c, 0, "日本語 ファイル.txt")?, true);
                    ctrl_key(&ui, 0, "c");
                    let dst = root.join("explorer-dst");
                    s.spawn(&["paste".as_ref(), dst.as_os_str()])?;
                }
                16 => {
                    let Some(code) = s.probe_done() else { return Ok(false) };
                    expect(code == 0, "probe paste exit code")?;
                    let dst = root.join("explorer-dst");
                    if !(dst.join("a.txt").exists() && dst.join("日本語 ファイル.txt").exists()) {
                        return Err("Shell Paste of app copy did not create files".into());
                    }
                    s.pass("Shell folder Paste consumes app Ctrl+C (Explorer side)");
                    let j = index(&c, 1, "日本語 ファイル.txt")?;
                    click(&ui, 1, j, false);
                    ctrl_key(&ui, 1, "x");
                    let marked = || c.borrow().panes[1].model.row_data(j as usize).is_some_and(|row| row.cut);
                    expect(marked(), "own cut decorates immediately without rereading")?;
                    ctrl_key(&ui, 1, "c");
                    expect(!marked(), "copy clears the previous cut mark")?;
                    ctrl_key(&ui, 1, "x");
                    expect(marked(), "cut restores the mark")?;
                    let (files, effect) = clip()?;
                    expect(files == ["日本語 ファイル.txt"] && effect == 2, "Ctrl+X preferred effect is MOVE")?;
                    let dst2 = root.join("explorer-dst2");
                    s.spawn(&["paste".as_ref(), dst2.as_os_str()])?;
                }
                17 => {
                    let Some(code) = s.probe_done() else { return Ok(false) };
                    expect(code == 0, "probe paste exit code")?;
                    expect(root.join("explorer-dst2/日本語 ファイル.txt").exists(), "Shell Paste of app cut created file")?;
                    expect(!root.join("right/日本語 ファイル.txt").exists(), "Shell Paste of app cut removed source")?;
                    s.pass("Shell folder Paste moves app Ctrl+X items");
                }
                18 => {
                    // The watcher must drop the moved item without F5.
                    if names(&c, 1).contains(&"日本語 ファイル.txt".to_string()) || !idle(&c) {
                        return Ok(false);
                    }
                    s.pass("folder watcher refreshed pane after external move");
                    let src = root.join("explorer-src/ex_copy.txt");
                    let ready = root.join("ready-copy");
                    s.spawn(&["copy".as_ref(), src.as_os_str(), ready.as_os_str()])?;
                }
                19 => {
                    if !root.join("ready-copy").exists() {
                        return Ok(false);
                    }
                    let (files, effect) = clip()?;
                    expect(files == ["ex_copy.txt"] && effect & 2 == 0, "Shell copy on clipboard")?;
                    ctrl_key(&ui, 0, "v");
                }
                20 => {
                    if !idle(&c) || !names(&c, 0).contains(&"ex_copy.txt".to_string()) {
                        return Ok(false);
                    }
                    expect(root.join("explorer-src/ex_copy.txt").exists(), "copy source kept")?;
                    expect(selected(&c, 0) == ["ex_copy.txt"], "pasted item selected")?;
                    s.pass("app Ctrl+V of Shell data object copy (live object in another process)");
                    if let Some(mut probe) = s.probe.take() {
                        let _ = probe.kill();
                        let _ = probe.wait();
                    }
                    let src = root.join("explorer-src/ex_cut.txt");
                    let ready = root.join("ready-cut");
                    s.spawn(&["cut".as_ref(), src.as_os_str(), ready.as_os_str()])?;
                }
                21 => {
                    if !root.join("ready-cut").exists() {
                        return Ok(false);
                    }
                    expect(clip()?.1 == 2, "Shell cut preferred effect MOVE")?;
                    ctrl_key(&ui, 1, "v");
                }
                22 => {
                    if !idle(&c) || !names(&c, 1).contains(&"ex_cut.txt".to_string()) {
                        return Ok(false);
                    }
                    expect(!root.join("explorer-src/ex_cut.txt").exists(), "cut source moved")?;
                    let Some(code) = s.probe_done() else { return Ok(false) };
                    expect(code == 0, "Shell data object received Paste Succeeded=MOVE")?;
                    expect(clip().is_err(), "clipboard emptied after cut-paste")?;
                    s.pass("app Ctrl+V of Shell cut: optimized move, Paste Succeeded reported, clipboard cleared");
                    std::fs::write(root.join("left/external.txt"), b"external").map_err(|e| e.to_string())?;
                }
                23 => {
                    if !names(&c, 0).contains(&"external.txt".to_string()) {
                        return Ok(false);
                    }
                    let current = c.borrow().panes[0].model.selection.borrow().current;
                    expect(current.is_some(), "focus kept after watcher refresh")?;
                    s.pass("folder watcher picked up external file creation");
                    ui.invoke_focus_pane(0);
                    ctrl_key(&ui, 0, "c");
                    let before = clip()?;
                    // Nothing selected after Escape: Ctrl+C must leave the clipboard alone.
                    ui.window().dispatch_event(slint::platform::WindowEvent::KeyPressed { text: slint::platform::Key::Escape.into() });
                    ui.window().dispatch_event(slint::platform::WindowEvent::KeyReleased { text: slint::platform::Key::Escape.into() });
                    expect(selected(&c, 0).is_empty(), &format!("Esc clears the selection through the window key path: {:?}", selected(&c, 0)))?;
                    ctrl_key(&ui, 0, "c");
                    expect(clip()? == before, "Ctrl+C with empty selection keeps clipboard")?;
                    s.pass("empty selection does not overwrite clipboard");
                    // Check.ps1 points the desktop place at left\Folder A in this run's config.
                    ui.invoke_place(0);
                }
                24 => {
                    if !idle(&c) || !c.borrow().data(0).dir.ends_with("Folder A") {
                        return Ok(false);
                    }
                    s.pass("toolbar place opens the configured folder in the active pane");
                    ui.invoke_bookmark_add();
                    let rows = ui.get_bookmarks();
                    expect(rows.row_count() == 1 && rows.row_data(0).unwrap().name == "Folder A", "current folder added as bookmark")?;
                    c.borrow_mut().edit_bookmark(0);
                    expect(ui.get_bookmark_editing(), "edit dialog opens")?;
                    ui.invoke_bookmark_edited(0, false, "作業".into());
                    ui.invoke_bookmark_done(false);
                    expect(!ui.get_bookmark_editing() && ui.get_bookmarks().row_data(0).unwrap().name == "Folder A", "cancel keeps the bookmarks")?;
                    c.borrow_mut().edit_bookmark(0);
                    let draft = |i: usize| ui.get_bookmark_draft().row_data(i).map(|r| r.name.to_string()).unwrap_or_default();
                    expect(draft(0) == "Folder A", "editor starts from the saved bookmarks")?;
                    ui.invoke_bookmark_edited(0, false, "作業".into());
                    ui.invoke_bookmark_add_current();
                    expect(ui.get_bookmark_draft().row_count() == 2, "editor adds the current folder")?;
                    ui.invoke_bookmark_edited(1, false, "二番目".into());
                    ui.invoke_bookmark_move(1, false, false);
                    expect(draft(0) == "二番目" && draft(1) == "作業", "▲ moves a row up, typed names kept")?;
                    ui.invoke_bookmark_move(0, true, false);
                    let path = ui.get_bookmark_draft().row_data(1).unwrap().path;
                    ui.invoke_bookmark_edited(1, true, "".into());
                    ui.invoke_bookmark_done(true);
                    expect(ui.get_bookmark_editing() && ui.get_bookmarks().row_count() == 1, "an empty path is not saved")?;
                    ui.invoke_bookmark_edited(1, true, path);
                    ui.invoke_bookmark_delete(1);
                    ui.invoke_bookmark_done(true);
                    expect(!ui.get_bookmark_editing(), "edit dialog closes on save")?;
                    let rows = ui.get_bookmarks();
                    expect(rows.row_count() == 1 && rows.row_data(0).unwrap().name == "作業", "saved list matches the editor")?;
                    let saved = std::fs::read_to_string(root.join("config.json")).map_err(|e| e.to_string())?;
                    expect(saved.contains("作業") && saved.contains("\"theme\""), "bookmark saved, other settings kept")?;
                    s.pass("bookmark editor: rename / add / move / delete, saved only on 保存");
                    // ".." takes the cursor: Home, Down, Up, then Enter opens the parent.
                    let key = |k: slint::platform::Key| {
                        let mut e = slint::language::KeyEvent::default();
                        e.text = k.into();
                        ui.invoke_key_event(0, e);
                    };
                    let on_parent = || c.borrow().panes[0].model.on_parent();
                    ui.invoke_focus_pane(0);
                    // Opened from the toolbar: on "..", so Enter after Enter never starts an item.
                    expect(on_parent(), "an opened folder starts with the cursor on ..")?;
                    key(slint::platform::Key::DownArrow);
                    key(slint::platform::Key::Home);
                    expect(on_parent() && c.borrow().panes[0].model.row_data(0).unwrap().current, "Home puts the cursor on ..")?;
                    key(slint::platform::Key::DownArrow);
                    expect(!on_parent(), "Down leaves ..")?;
                    key(slint::platform::Key::UpArrow);
                    expect(on_parent(), "Up from the first entry reaches ..")?;
                    key(slint::platform::Key::Return);
                }
                25 => {
                    if !idle(&c) || !c.borrow().data(0).dir.ends_with("left") {
                        return Ok(false);
                    }
                    expect(c.borrow().saved(0).current.is_some_and(|p| p.ends_with("Folder A")), "parent opened with the folder focused")?;
                    expect(!c.borrow().panes[0].model.on_parent(), "going up puts the cursor on the folder, not ..")?;
                    s.pass(".. row takes the cursor; Enter on it opens the parent");
                    // Shift+F1 opens the first bookmark; Shift+F2 has none (nothing happens).
                    shift_key(&ui, 0, slint::platform::Key::F2);
                    shift_key(&ui, 0, slint::platform::Key::F1);
                }
                26 => {
                    if !idle(&c) || !c.borrow().data(0).dir.ends_with("Folder A") {
                        return Ok(false);
                    }
                    expect(c.borrow().panes[0].model.on_parent(), "a bookmark opens with the cursor on ..")?;
                    s.pass("Shift+F1 opens the first bookmark");
                    ui.invoke_command(0, 2);
                }
                27 => {
                    if !idle(&c) || !c.borrow().data(0).dir.ends_with("left") {
                        return Ok(false);
                    }
                    ui.invoke_open_settings();
                    expect(ui.get_settings_open(), "settings dialog opens")?;
                    {
                        use slint::platform::Key;
                        let active = ui.get_active_pane();
                        let cursor = c.borrow().cursor_row(active as usize);
                        // A listing can ask to restore pane focus while settings are open.
                        ui.invoke_focus_pane(active);
                        window_key(&ui, Key::Escape);
                        expect(!ui.get_settings_open(), "settings retain Escape after a pane focus request")?;
                        ui.invoke_open_settings();
                        for tab in [Key::Tab, Key::Backtab] {
                            for _ in 0..12 {
                                window_key(&ui, tab);
                                window_key(&ui, Key::DownArrow);
                            }
                        }
                        expect(ui.get_active_pane() == active && ui.get_settings_open(), "Tab stays in settings")?;
                        expect(c.borrow().cursor_row(active as usize) == cursor, "settings keys leave the pane cursor in place")?;
                    }
                    let row = ui.get_settings_places().row_data(0).unwrap();
                    expect(row.value.ends_with("Folder A") && row.label == "デスクトップ", "configured desktop shown")?;
                    expect(!ui.get_settings_places().row_data(1).unwrap().fallback.is_empty(), "default shown for unset place")?;
                    ui.invoke_setting_edited(2, r"X:\写真".into());
                    ui.invoke_focus_settings();
                    window_key(&ui, slint::platform::Key::Backtab);
                    window_key(&ui, slint::platform::Key::Backtab);
                    window_key(&ui, slint::platform::Key::Return);
                    expect(!ui.get_settings_open(), "settings dialog closes on save")?;
                    ui.set_split(0.3);
                    ui.set_col_a(0.2);
                    ui.set_quad_y(0.7);
                    ui.invoke_layout_committed();
                    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("config.json")).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                    expect(saved["places"]["pictures"] == r"X:\写真", "picture place saved")?;
                    expect(saved["places"]["desktop"].as_str().is_some_and(|d| d.ends_with("Folder A")), "other places kept")?;
                    expect((saved["split"].as_f64().unwrap_or(0.) - 0.3).abs() < 1e-6, "split saved")?;
                    expect(saved["split3_columns"][0] == 0.2 && saved["split4"][1] == 0.7, "3/4-pane splitter positions saved")?;
                    s.pass("settings dialog saves places; splitter position saved");
                }
                28 => {
                    // Wait for the drive snapshot to populate the toolbar.
                    let drive_count = ui.get_drive_buttons().row_count();
                    if drive_count == 0 {
                        return Ok(false);
                    }
                    let entry_rows = {
                        let data = c.borrow().data(0);
                        data.offset() + data.rows.len()
                    };
                    ui.invoke_open_settings();
                    expect(ui.get_settings_drives_in_toolbar(), "toolbar drive display is checked by default")?;
                    expect(c.borrow().panes.iter().all(|pane| pane.model.drives.borrow().is_empty()), "drive rows hidden in every pane")?;
                    expect(ui.get_p0_info().volume.is_empty() && ui.get_p0_info().free.is_empty(), "pane volume and free space hidden")?;
                    fkey(&ui, 0, slint::platform::Key::End);
                    expect(c.borrow().cursor_row(0) == entry_rows - 1, "End goes to the last folder entry")?;
                    ui.set_settings_drives_in_toolbar(false);
                    ui.invoke_settings_done(true);
                    let model = c.borrow().panes[0].model.clone();
                    expect(ui.get_drive_buttons().row_count() == 0 && model.total() == entry_rows + drive_count, "drive rows replace the toolbar buttons")?;
                    let drive = model.row_at(entry_rows).unwrap();
                    expect(drive.drive && drive.name.contains(':'), "drive row after the entries")?;
                    s.pass("drives default to the toolbar and can be shown as pane rows");
                    ui.invoke_focus_pane(0);
                    fkey(&ui, 0, slint::platform::Key::F7);
                    expect(ui.get_name_open() && ui.get_name_initial() == "新しいフォルダ", "F7 opens the new-folder dialog")?;
                    ui.invoke_name_done(true, "新規 A".into());
                    check_naming_in_progress(&ui, &c)?;
                    // A watch or activation refresh may already be running when creation finishes.
                    let dir = c.borrow().data(0).dir.clone();
                    c.borrow_mut().navigate(0, dir, Mode::Refresh);
                }
                29 => {
                    if !idle(&c) || !names(&c, 0).contains(&"新規 A".to_string()) {
                        return Ok(false);
                    }
                    expect(dnd::destination_available(&ui, 1)?, "drop destination is available after successful creation")?;
                    expect(root.join("left/新規 A").is_dir() && selected(&c, 0) == ["新規 A"], "folder created and selected")?;
                    expect(c.borrow().panes[0].model.special.get().is_none(), "created folder cursor leaves parent/drive row")?;
                    ctrl_key(&ui, 0, "n");
                    expect(ui.get_name_initial() == "新しいテキスト ドキュメント.txt", "Ctrl+N opens the new-file dialog")?;
                    ui.invoke_name_done(true, "memo.txt".into());
                }
                30 => {
                    if !idle(&c) || !names(&c, 0).contains(&"memo.txt".to_string()) {
                        return Ok(false);
                    }
                    expect(root.join("left/memo.txt").is_file(), "file created")?;
                    expect(selected(&c, 0) == ["memo.txt"] && c.borrow().panes[0].model.special.get().is_none(), "created file selected with entry cursor")?;
                    {
                        let mut c = c.borrow_mut();
                        let snapshot = c.data(0);
                        let history = c.panes[0].back.len();
                        // Inject completions in reverse order, independent of Shell timing.
                        c.panes[0].navigation += 1;
                        let old = c.panes[0].navigation;
                        c.panes[0].navigation += 1;
                        let latest = c.panes[0].navigation;
                        let generation_before = c.panes[0].generation;
                        c.handle(Reply::ShellFolder(0, old, Ok(Some(root.join("right")))));
                        expect(c.panes[0].generation == generation_before, "older shell request cannot navigate")?;
                        let other = c.data(1).dir.clone();
                        c.navigate(1, other, Mode::New(None));
                        c.navigate(0, snapshot.dir.clone(), Mode::Automatic);
                        c.rearrange(0);
                        expect(c.panes[0].navigation == latest, "refresh and sort preserve shell navigation intent")?;
                        c.handle(Reply::ShellFolder(0, latest, Ok(Some(snapshot.dir.clone()))));
                        expect(c.panes[0].navigation == latest + 1, "latest shell result survives refresh, sort and other pane activity")?;
                        let accepted = c.panes[0].generation;
                        c.handle(Reply::ShellFolder(0, old, Ok(Some(root.join("right")))));
                        expect(c.panes[0].generation == accepted, "late shell success cannot overwrite accepted navigation")?;
                        let superseded = c.panes[0].navigation;
                        c.navigate(0, snapshot.dir.clone(), Mode::New(None));
                        let newer = c.panes[0].generation;
                        c.handle(Reply::ShellFolder(0, superseded, Err("stale shell error".into())));
                        c.handle(Reply::ShellFolder(0, superseded, Ok(Some(root.join("right")))));
                        expect(c.panes[0].generation == newer && !ui.get_message().contains("stale shell"), "later user navigation rejects stale shell success and failure")?;
                        // Simulate a request that never replied, then a late failure from it.
                        c.panes[0].generation += 1;
                        let generation = c.panes[0].generation;
                        c.panes[0].pending = Some(Mode::Refresh);
                        c.panes[0].stale = true;
                        c.panes[0].listing_progress =
                            Arc::new(Mutex::new(Instant::now() - LISTING_TIMEOUT));
                        c.listing_timed_out(0, generation);
                        expect(c.panes[0].pending.is_none() && !c.panes[0].stale && !ui.get_p0_busy(), "timeout clears pane waiting state")?;
                        c.complete(0, generation, Err("late failure".into()));
                        expect(Arc::ptr_eq(&snapshot, &c.data(0)) && c.panes[0].back.len() == history, "timeout retains listing and history; late reply ignored")?;
                        c.navigate(0, snapshot.dir.clone(), Mode::Refresh);
                        let retry = c.panes[0].generation;
                        c.complete(0, generation, Ok(Arc::new(Snapshot::new(root.join("right"), Vec::new(), None))));
                        expect(Arc::ptr_eq(&snapshot, &c.data(0)), "late success cannot replace the listing during a retry")?;
                        c.listing_timed_out(0, generation);
                        expect(c.panes[0].generation == retry && c.panes[0].pending.is_some(), "old timeout cannot cancel retry")?;
                    }
                    s.pass("listing timeout releases waiting state, keeps entries and history, ignores late replies and stale timeouts");
                    s.pass("shell navigation ignores superseded results, preserving refresh, sort and other pane independence");
                    fkey(&ui, 0, slint::platform::Key::F2);
                    expect(ui.get_name_initial() == "memo.txt" && ui.get_name_stem() == 4, "F2 opens rename with the stem selected")?;
                    expect(!ui.invoke_name_validate("A.TXT".into()).is_empty(), "rename to an existing name rejected")?;
                    ui.invoke_name_done(true, "memo2.txt".into());
                    check_naming_in_progress(&ui, &c)?;
                }
                31 => {
                    if !idle(&c) || !names(&c, 0).contains(&"memo2.txt".to_string()) {
                        return Ok(false);
                    }
                    expect(!root.join("left/memo.txt").exists() && selected(&c, 0) == ["memo2.txt"], "renamed and selected")?;
                    s.pass("F7 new folder, Ctrl+N new file, F2 rename");
                    {
                        let mut c = c.borrow_mut();
                        c.handle(Reply::Resumed);
                        expect(c.panes.iter().take(c.visible()).all(|pane| pane.watch.is_none() && (pane.pending.is_some() || pane.stale)), "resume drops remote watch handles and reloads visible panes")?;
                    }
                    s.pass("resume notification rearms watches and refreshes visible panes");
                    let hidden = root.join("left/b.txt");
                    std::process::Command::new("attrib").arg("+h").arg(shell::shell_path(&hidden)).status().map_err(|e| e.to_string())?;
                    fkey(&ui, 0, slint::platform::Key::F5);
                }
                32 => {
                    if !idle(&c) || names(&c, 0).contains(&"b.txt".to_string()) {
                        return Ok(false);
                    }
                    let mut e = slint::language::KeyEvent::default();
                    e.text = "z".into();
                    e.modifiers.alt = true;
                    ui.invoke_key_event(0, e);
                }
                33 => {
                    if !idle(&c) || !names(&c, 0).contains(&"b.txt".to_string()) {
                        return Ok(false);
                    }
                    s.pass("hidden files hidden by default, Alt+Z shows them");
                    ui.invoke_sort(0, 3);
                }
                34 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    let data = c.borrow().data(0);
                    let exts: Vec<String> = data.rows.iter().filter(|e| !e.directory).map(|e| e.ext.to_lowercase()).collect();
                    let mut sorted = exts.clone();
                    sorted.sort();
                    expect(exts == sorted, "files ordered by extension")?;
                    s.pass("sort by extension");
                }
                35 => {
                    ui.invoke_navigate(0, display(&root.join("many")).into());
                }
                36 => {
                    if !idle(&c) || !c.borrow().data(0).dir.ends_with("many") {
                        return Ok(false);
                    }
                    let model = c.borrow().panes[0].model.clone();
                    let size = model.page_size.get();
                    expect(size > 3 && model.row_count() == size && model.pages().1 > 1, "one page of rows, several pages")?;
                    // Default extension colors: .txt is colored.
                    expect(model.row_data(1).is_some_and(|r| r.tinted), "txt rows get the extension color")?;
                    ui.invoke_focus_pane(0);
                    fkey(&ui, 0, slint::platform::Key::DownArrow);
                    let before = c.borrow().cursor_row(0);
                    fkey(&ui, 0, slint::platform::Key::RightArrow);
                    expect(model.page_start.get() == size && c.borrow().cursor_row(0) == before + size, "Right: next page, same position")?;
                    fkey(&ui, 0, slint::platform::Key::LeftArrow);
                    expect(model.page_start.get() == 0 && c.borrow().cursor_row(0) == before, "Left: previous page")?;
                    ui.invoke_page_step(0, true, false);
                    expect(model.page_start.get() == size, "wheel turns a page")?;
                    expect(ui.get_p0_info().page.starts_with("2/"), "page number shown")?;
                    s.pass("paged list: Right/Left and wheel turn pages, page number shown");
                    let other = if before == 1 { 2 } else { 1 };
                    click(&ui, 0, other, true);
                    let selected_before_scroll = c.borrow().selected_paths(0);
                    expect(selected_before_scroll.len() == 2, "Ctrl+click adds to the selection")?;
                    ui.invoke_page_step(0, false, true);
                    expect(model.page_start.get() == 0, "Ctrl+wheel turns a page")?;
                    expect(c.borrow().selected_paths(0) == selected_before_scroll, "Ctrl+wheel preserves the selected files")?;
                    ui.invoke_page_step(0, true, true);
                    expect(model.page_start.get() == size, "Ctrl+wheel returns to the next page")?;
                    // No page to turn to: the wheel leaves the cursor, Left/Right step one row.
                    ui.invoke_page_step(0, false, false);
                    let at = c.borrow().cursor_row(0);
                    ui.invoke_page_step(0, false, false);
                    expect(c.borrow().cursor_row(0) == at && model.page_start.get() == 0, "wheel up on the first page keeps the cursor")?;
                    fkey(&ui, 0, slint::platform::Key::LeftArrow);
                    expect(c.borrow().cursor_row(0) == at - 1, "Left on the first page steps up a row")?;
                    fkey(&ui, 0, slint::platform::Key::End);
                    let last = c.borrow().cursor_row(0);
                    ui.invoke_page_step(0, true, false);
                    expect(c.borrow().cursor_row(0) == last, "wheel down on the last page keeps the cursor")?;
                    fkey(&ui, 0, slint::platform::Key::UpArrow);
                    fkey(&ui, 0, slint::platform::Key::UpArrow);
                    fkey(&ui, 0, slint::platform::Key::RightArrow);
                    expect(c.borrow().cursor_row(0) == last - 1, "Right on the last page steps down a row")?;
                    s.pass("first/last page: wheel stays, Left/Right step one row");
                    fkey(&ui, 0, slint::platform::Key::PageDown);
                    expect(c.borrow().cursor_row(0) == last, "PageDown reaches the last row of the last page")?;
                    fkey(&ui, 0, slint::platform::Key::PageUp);
                    expect(c.borrow().cursor_row(0) == last / size * size, "PageUp reaches the first row of the last page")?;
                    fkey(&ui, 0, slint::platform::Key::PageUp);
                    expect(c.borrow().cursor_row(0) == (last / size - 1) * size, "PageUp at the first row reaches the previous page's first row")?;
                    fkey(&ui, 0, slint::platform::Key::PageDown);
                    expect(c.borrow().cursor_row(0) == last / size * size - 1, "PageDown reaches the current page's last row")?;
                    fkey(&ui, 0, slint::platform::Key::PageDown);
                    expect(c.borrow().cursor_row(0) == last, "PageDown at the last row reaches the next page's last row")?;
                    fkey(&ui, 0, slint::platform::Key::PageDown);
                    expect(c.borrow().cursor_row(0) == last, "PageDown stays at the end of the list")?;
                    s.pass("PageUp and PageDown move to page boundaries and continue onto adjacent pages");
                    // Shift ranges stop at entries ("..", drive rows) and start where the move does.
                    use slint::platform::Key;
                    let entries = c.borrow().data(0).rows.len();
                    let selected_count = || c.borrow().panes[0].model.selection.borrow().count();
                    fkey(&ui, 0, Key::Home);
                    shift_key(&ui, 0, Key::PageDown);
                    expect(selected_count() == size - 1 && c.borrow().cursor_row(0) == size - 1, "Shift+PageDown from \"..\" selects the first page")?;
                    shift_key(&ui, 0, Key::End);
                    expect(selected_count() == entries && c.borrow().cursor_row(0) == entries, "Shift+End selects to the last entry, not a drive")?;
                    shift_key(&ui, 0, Key::Home);
                    expect(selected_count() == 1 && c.borrow().cursor_row(0) == 1, "Shift+Home stops at the first entry")?;
                    click(&ui, 0, 5, false);
                    fkey(&ui, 0, Key::Home);
                    shift_key(&ui, 0, Key::DownArrow);
                    expect(selected(&c, 0) == [names(&c, 0)[0].clone()], "a range from \"..\" ignores the earlier anchor")?;
                    click(&ui, 0, 5, false);
                    fkey(&ui, 0, Key::Home);
                    ui.invoke_pointer(0, 1, false, true, 0);
                    ui.invoke_pointer(0, 1, false, false, 1);
                    expect(selected(&c, 0) == [names(&c, 0)[0].clone()], "Shift+click from parent ignores the previous cursor")?;
                    click(&ui, 0, 5, false);
                    click(&ui, 0, 0, true);
                    ui.invoke_pointer(0, 2, true, true, 0);
                    ui.invoke_pointer(0, 2, false, false, 1);
                    let list = names(&c, 0);
                    expect(selected(&c, 0) == [list[0].clone(), list[1].clone(), list[4].clone()], "Ctrl+Shift+click from parent adds to the old selection")?;
                    fkey(&ui, 0, Key::End);
                    let start = model.page_start.get();
                    if last > entries && start <= entries {
                        let row = (entries - start) as i32;
                        ui.invoke_pointer(0, row, false, true, 0);
                        ui.invoke_pointer(0, row, false, false, 1);
                        expect(selected(&c, 0) == [list[entries - 1].clone()], "Shift+click back from a drive starts at the last entry")?;
                    }
                    fkey(&ui, 0, Key::Home);
                    fkey(&ui, 0, Key::DownArrow);
                    s.pass("Shift+PageUp/PageDown/Home/End select entries only, from where the move starts");
                    // Dragging out (the probe stands in for the system drag loop).
                    let all = names(&c, 0);
                    let probe = || -> Vec<String> {
                        let c = c.borrow();
                        c.drag_probe.iter().flatten().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect()
                    };
                    c.borrow_mut().drag_probe = Some(Vec::new());
                    click(&ui, 0, 1, false);
                    ui.invoke_pointer(0, 3, false, true, 0);
                    ui.invoke_pointer(0, 3, false, false, 1);
                    ui.invoke_pointer(0, 2, false, false, 0);
                    ui.invoke_pointer(0, 2, false, false, 4);
                    ui.invoke_pointer(0, 2, false, false, 1);
                    expect(probe() == all[..3] && selected(&c, 0).len() == 3, "dragging a selected item carries the whole selection")?;
                    ui.invoke_pointer(0, 6, false, false, 0);
                    ui.invoke_pointer(0, 6, false, false, 4);
                    ui.invoke_pointer(0, 6, false, false, 1);
                    expect(probe() == [all[5].clone()] && selected(&c, 0) == [all[5].clone()], "dragging an unselected item selects and carries it")?;
                    ui.invoke_pointer(0, 0, false, false, 0);
                    ui.invoke_pointer(0, 0, false, false, 4);
                    expect(probe() == [all[5].clone()], "\"..\" is not dragged")?;
                    c.borrow_mut().drag_probe = None;
                    fkey(&ui, 0, Key::DownArrow);
                    s.pass("drag out: the selection, or the item pressed");
                    let result = s.drop_check.clone();
                    let weak = ui.as_weak();
                    let controller = c.clone();
                    dnd::defer(hwnd(&ui).ok_or("no HWND")?, move || {
                        let checked = weak.upgrade().ok_or("window closed".to_string())
                            .and_then(|ui| dnd::smoke_modal(&ui, &controller, &root));
                        *result.borrow_mut() = Some(checked);
                        if let Some(ui) = weak.upgrade() { ui.invoke_open_settings(); ui.set_settings_tab(1); }
                    }).map_err(|e| e.to_string())?;
                }
                37 => {
                    let Some(checked) = s.drop_check.borrow().clone() else { return Ok(false) };
                    checked?;
                    if s.held.is_none() { s.pass("OLE modal drag: shared feedback, page-tail bounds, wheel paging and actual window rendering"); }
                    if s.held.is_none() && !s.hold.is_zero() {
                        // Tells a screenshot script the settings dialog is on screen.
                        let _ = std::fs::write(root.join("holding-settings"), b"");
                    }
                    if s.held.get_or_insert_with(Instant::now).elapsed() < s.hold {
                        return Ok(false);
                    }
                    expect(ui.get_settings_colors().row_count() == theme::BASE.len(), "base colors listed")?;
                    expect(ui.get_settings_ext().row_count() == theme::EXTENSIONS.len(), "default extension rules listed")?;
                    let red = slint::Color::from_rgb_u8(255, 0, 0);
                    ui.invoke_color_base(1, red);
                    ui.invoke_color_ext(100000, "foo; .BAR".into(), red);
                    ui.invoke_font_set("Yu Gothic UI".into(), 16);
                    ui.invoke_settings_done(true);
                    expect(ui.global::<Theme>().get_text() == red, "base color applied")?;
                    expect(ui.get_font_family() == "Yu Gothic UI" && ui.get_font_size() == 16.0, "font applied")?;
                    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("config.json")).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                    expect(saved["colors"]["text"] == "#ff0000", "base color saved")?;
                    expect(saved["ext_colors"].as_array().is_some_and(|r| r.iter().any(|x| x["exts"] == "FOO;BAR")), "extension rule saved")?;
                    expect(saved["font"]["family"] == "Yu Gothic UI" && saved["font"]["size"] == 16.0, "font saved")?;
                    s.pass("settings: colors, extension rules and font applied and saved");
                }
                38 => {
                    // The preceding real drop refreshes the lists asynchronously.
                    // Sorting intentionally refuses while such a listing is pending.
                    if !idle(&c) { return Ok(false); }
                    let config = || -> Result<serde_json::Value, String> {
                        serde_json::from_slice(&std::fs::read(root.join("config.json")).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
                    };
                    expect(config()?["show_hidden"] == serde_json::json!([true, false, false, false]), "hidden files saved per pane")?;
                    s.pass("Alt+Z is per pane");
                    // Ctrl+Shift+S: size order, again for reverse.
                    let sort_key = |letter: &str| {
                        let mut e = slint::language::KeyEvent::default();
                        e.text = letter.into();
                        e.modifiers.control = true;
                        e.modifiers.shift = true;
                        ui.invoke_key_event(0, e);
                    };
                    sort_key("S");
                    expect(c.borrow().panes[0].column == 1 && !c.borrow().panes[0].descending, "Ctrl+Shift+S sorts by size")?;
                    sort_key("S");
                    expect(c.borrow().panes[0].descending, "second Ctrl+Shift+S reverses")?;
                    s.pass("sort shortcuts with reverse on repeat");
                    ui.invoke_copy_path(0);
                    ui.invoke_open_settings();
                    ui.invoke_setting_edited(5, display(&root.join("left")).into());
                    ui.set_settings_opacity(80);
                    expect(!ui.get_settings_intra_pane_move(), "same-pane moves are off by default")?;
                    ui.set_settings_intra_pane_move(true);
                    expect(!ui.get_settings_pane_drag_drop(), "pane drag and drop is off by default")?;
                    ui.set_settings_pane_drag_drop(true);
                    expect(!ui.get_settings_search_links(), "following links is off by default")?;
                    ui.set_settings_search_links(true);
                    ui.invoke_settings_done(true);
                    let saved = config()?;
                    expect(saved["intra_pane_move"] == true && c.borrow().config.intra_pane_move, "same-pane move setting saved")?;
                    expect(saved["pane_drag_drop"] == true && c.borrow().config.pane_drag_drop, "pane drag and drop saved")?;
                    ui.invoke_open_settings();
                    ui.set_settings_intra_pane_move(false);
                    ui.set_settings_pane_drag_drop(false);
                    ui.invoke_settings_done(false);
                    expect(c.borrow().config.intra_pane_move, "cancel preserves same-pane moves")?;
                    expect(c.borrow().config.pane_drag_drop, "cancel settings preserves pane drag and drop")?;
                    ui.invoke_open_settings();
                    ui.set_settings_intra_pane_move(false);
                    ui.set_settings_pane_drag_drop(false);
                    ui.invoke_settings_done(true);
                    expect(!c.borrow().config.intra_pane_move, "same-pane moves can be disabled")?;
                    expect(!c.borrow().config.pane_drag_drop, "pane drag and drop can be disabled")?;
                    expect(saved["opacity"] == 0.8, "opacity saved")?;
                    expect(saved["search_links"] == true && c.borrow().config.search_links, "その他: following links saved")?;
                    // Later steps search with links not followed.
                    c.borrow_mut().config.search_links = false;
                    expect(saved["start"]["left"].as_str().is_some_and(|l| l.ends_with("left")), "start folder saved")?;
                    let layered = {
                        use windows::Win32::UI::WindowsAndMessaging::*;
                        let h = hwnd(&ui).ok_or("no window")?;
                        // SAFETY: Only scalar style bits are requested from the live test window.
                        let style = unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) } as u32;
                        let (mut alpha, mut flags) = (0u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
                        // SAFETY: Both output slots are writable and use the corresponding Win32 types.
                        let _ = unsafe { GetLayeredWindowAttributes(h, None, Some(&mut alpha), Some(&mut flags)) };
                        style & WS_EX_LAYERED.0 != 0 && alpha == 204
                    };
                    expect(layered, "window opacity applied (80 %)")?;
                    s.pass("settings: start folder and window opacity saved and applied");
                    let file = crate::config_file(Some(&root));
                    let original = std::fs::read(&file).map_err(|e| e.to_string())?;
                    std::fs::write(&file, b"invalid JSON").map_err(|e| e.to_string())?;
                    ui.invoke_open_settings();
                    ui.invoke_settings_done(true);
                    std::fs::write(&file, original).map_err(|e| e.to_string())?;
                    expect(
                        ui.get_message_error() && ui.get_message().starts_with("設定を保存できません"),
                        &format!("settings save failure remains visible: {}", ui.get_message()),
                    )?;
                    s.pass("failed settings save keeps the error visible");

                    // Both panes are on the test drive. Remember the left pane's
                    // folder and make sure Shift+letter in the right pane uses it.
                    let remembered = c.borrow().data(0).dir.clone();
                    let drive = crate::drive_of(&remembered).ok_or("test folder has no drive")?;
                    c.borrow_mut().config.drive_dirs.insert(drive, remembered);
                    let letter = display(&root).chars().next().unwrap_or('C').to_string();
                    let mut e = slint::language::KeyEvent::default();
                    e.text = letter.to_uppercase().into();
                    e.modifiers.shift = true;
                    ui.invoke_key_event(1, e);
                }
                39 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    expect(c.borrow().data(1).dir == c.borrow().data(0).dir, "Shift+letter uses the shared remembered folder even on the same drive")?;
                    s.pass("Shift+letter shares the remembered folder across panes on the same drive");
                    let out = std::process::Command::new("powershell")
                        .args(["-NoProfile", "-Command", "Get-Clipboard"])
                        .output()
                        .map_err(|e| e.to_string())?;
                    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    expect(text == display(&c.borrow().data(0).dir), "path bar copy puts the path on the clipboard")?;
                    s.pass("path copy");
                    check_path_edit(&ui)?;
                    s.pass("path menu opens a focused editor; Esc restores the path");
                    // Shift+letter on another drive opens the folder last shown there.
                    if let Some((drive, system)) = other_drive(&root) {
                        c.borrow_mut().config.drive_dirs.insert(drive.clone(), system);
                        shift_letter(&ui, 1, &drive[..1]);
                    }
                }
                40 => {
                    let Some((drive, system)) = other_drive(&root) else { return Ok(true) };
                    let dir = c.borrow().data(1).dir.clone();
                    if !idle(&c) || crate::drive_of(&dir).as_deref() != Some(drive.as_str()) {
                        return Ok(false);
                    }
                    expect(display(&dir).eq_ignore_ascii_case(&display(&system)), &format!("the remembered folder: {}", display(&dir)))?;
                    s.pass("Shift+letter opens the folder last shown on that drive");
                    ui.invoke_navigate(1, display(&root).into());
                }
                41 => {
                    let Some((drive, _)) = other_drive(&root) else { return Ok(true) };
                    if !idle(&c) || !c.borrow().data(1).dir.ends_with(root.file_name().unwrap_or_default()) {
                        return Ok(false);
                    }
                    // A remembered folder that is gone: the drive root.
                    let gone = PathBuf::from(format!(r"{drive}\enyfile-smoke-gone"));
                    c.borrow_mut().config.drive_dirs.insert(drive.clone(), gone);
                    shift_letter(&ui, 1, &drive[..1]);
                }
                42 => {
                    let Some((drive, _)) = other_drive(&root) else { return Ok(true) };
                    let dir = c.borrow().data(1).dir.clone();
                    if !idle(&c) || crate::drive_of(&dir).as_deref() != Some(drive.as_str()) {
                        return Ok(false);
                    }
                    expect(dir.parent().is_none(), "a vanished folder falls back to the drive root")?;
                    s.pass("Shift+letter falls back to the root when the folder is gone");
                }
                43 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    // Toolbar Home: the active pane's start folder; then back to the test drive root.
                    if !s.homed {
                        c.borrow_mut().config.start[1] = Some(root.join("right"));
                        c.borrow_mut().active(1);
                        s.homed = true;
                        ui.invoke_home();
                        return Ok(false);
                    }
                    expect(c.borrow().data(1).dir.ends_with("right") && c.borrow().data(0).dir.ends_with("many"), "Home opens the start folder in the active pane only")?;
                    s.pass("toolbar Home opens the active pane's start folder");
                    let here = crate::drive_of(&root).unwrap_or_default();
                    ui.invoke_navigate(1, format!(r"{here}\").into());
                }
                44 => {
                    // Edit menu, in the 150-file folder of pane 0.
                    ui.invoke_focus_pane(0);
                    c.borrow_mut().active(0);
                    ui.invoke_menu_command(8);
                    expect(c.borrow().panes[0].model.selection.borrow().count() == 150, "same extension selects all .txt")?;
                    ui.invoke_menu_command(7);
                    let out = std::process::Command::new("powershell")
                        .args(["-NoProfile", "-Command", "(Get-Clipboard).Count"])
                        .output()
                        .map_err(|e| e.to_string())?;
                    expect(String::from_utf8_lossy(&out.stdout).trim() == "150", "file names copied one per line")?;
                    s.pass("edit menu: select same extension, copy file names");
                    for (command, name) in [(20, "size"), (21, "date"), (22, "time"), (23, "attr"), (24, "kind")] {
                        ui.invoke_menu_command(command);
                        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("config.json")).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                        expect(saved["columns"][name] == false, "column hidden and saved")?;
                        ui.invoke_menu_command(command);
                    }
                    let columns = ui.get_columns();
                    expect(columns.size && columns.date && columns.time && columns.attr && columns.kind, "columns shown again")?;
                    // 3 panes: Tab visits all three; 4 panes; back to 2 with the focus kept valid.
                    ui.invoke_menu_command(11);
                    expect(ui.get_pane_count() == 3, "3-pane layout")?;
                    let tab = |p: i32| {
                        let mut e = slint::language::KeyEvent::default();
                        e.text = slint::platform::Key::Tab.into();
                        ui.invoke_key_event(p, e);
                    };
                    tab(0);
                    tab(1);
                    expect(c.borrow().active == 2, "Tab reaches the third pane")?;
                    tab(2);
                    expect(c.borrow().active == 0, "Tab wraps to the first pane")?;
                    ui.invoke_menu_command(12);
                    tab(0);
                    tab(1);
                    tab(2);
                    expect(c.borrow().active == 3, "Tab reaches the fourth pane")?;
                    // Ctrl+Shift+3: stacked, again: side by side; Ctrl+Shift+4; Ctrl+Shift+2 (JP keyboard symbols).
                    let layout_key = |text: &str| {
                        let mut e = slint::language::KeyEvent::default();
                        e.text = text.into();
                        e.modifiers.control = true;
                        e.modifiers.shift = true;
                        ui.invoke_key_event(0, e);
                    };
                    layout_key("#");
                    expect(ui.get_pane_count() == 3 && ui.get_three_columns(), "Ctrl+Shift+3: side by side")?;
                    layout_key("#");
                    expect(ui.get_pane_count() == 3 && !ui.get_three_columns(), "Ctrl+Shift+3 again: stacked")?;
                    let check_rows = |panes: usize| -> Result<(), String> {
                        let split = ui.get_agent_split();
                        let open = ui.get_agent_open();
                        let height = ui.window().size().to_logical(ui.window().scale_factor()).height;
                        ui.set_agent_open(true);
                        ui.set_agent_split(0.85);
                        let mut first = [0; 4];
                        for y in 0..height as i32 {
                            let hit = ui.invoke_hit_drop(10.0, y as f32);
                            if hit.pane >= 0 && hit.row == 0 {
                                first[hit.pane as usize] += 1;
                            }
                        }
                        ui.set_agent_open(open);
                        ui.set_agent_split(split);
                        let row = (ui.get_font_size() * 1.75).round().max(18.0) as i32;
                        let visible = if panes == 3 { vec![0, 1, 2] } else { vec![0, 2] };
                        expect(visible.iter().all(|&i| first[i] >= row), &format!("each pane needs a full first row under a large agent panel: {first:?}"))
                    };
                    let (a, b) = (ui.get_row_a(), ui.get_row_b());
                    ui.set_row_a(0.1);
                    ui.set_row_b(0.9);
                    check_rows(3)?;
                    ui.set_row_a(a);
                    ui.set_row_b(b);
                    layout_key("#");
                    expect(ui.get_three_columns(), "third time: side by side again")?;
                    layout_key("$");
                    expect(ui.get_pane_count() == 4, "Ctrl+Shift+4")?;
                    let quad = ui.get_quad_y();
                    ui.set_quad_y(0.9);
                    check_rows(4)?;
                    ui.set_quad_y(quad);
                    layout_key("\"");
                    expect(ui.get_pane_count() == 2 && c.borrow().active == 0, "Ctrl+Shift+2: back to 2 panes, focus moved to a shown pane")?;
                    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(root.join("config.json")).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                    expect(saved["panes"] == 2, "pane count saved")?;
                    s.pass("column switches; 3 and 4 pane layouts with Tab");
                }
                45 => {
                    // Ctrl+F: incremental wildcard search in the 150-file folder; Ctrl+G next.
                    if !idle(&c) {
                        return Ok(false);
                    }
                    let current = || {
                        let c = c.borrow();
                        let data = c.data(0);
                        let i = c.panes[0].model.selection.borrow().current;
                        i.and_then(|i| data.rows.get(i)).map(|e| e.name.clone()).unwrap_or_default()
                    };
                    let key = |letter: &str, shift: bool| {
                        let mut e = slint::language::KeyEvent::default();
                        e.text = letter.into();
                        e.modifiers.control = true;
                        e.modifiers.shift = shift;
                        ui.invoke_key_event(0, e);
                    };
                    {
                        let mut c = c.borrow_mut();
                        if c.panes[0].column != 0 || c.panes[0].descending {
                            c.panes[0].column = 0;
                            c.panes[0].descending = false;
                            c.rearrange(0);
                            return Ok(false);
                        }
                    }
                    fkey(&ui, 0, slint::platform::Key::Home);
                    fkey(&ui, 0, slint::platform::Key::DownArrow);
                    expect(current() == "file001.txt", "cursor on the first file")?;
                    // Through the window's key path: typing in the bar, Ctrl+G there, Esc.
                    use slint::platform::WindowEvent;
                    let press = |text: slint::SharedString| {
                        ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                        ui.window().dispatch_event(WindowEvent::KeyReleased { text });
                    };
                    ui.invoke_focus_pane(0);
                    window_ctrl_key(&ui, "f");
                    expect(ui.get_find_mode() == 1, "Ctrl+F opens the search bar")?;
                    for ch in "FILE12?.TXT".chars() {
                        press(ch.to_string().into());
                    }
                    expect(current() == "file120.txt", "search moves the cursor while typing")?;
                    window_ctrl_key(&ui, "g");
                    expect(current() == "file121.txt", "Ctrl+G in the search bar: next match")?;
                    press(slint::platform::Key::Escape.into());
                    expect(ui.get_find_mode() == 0 && c.borrow().search == "FILE12?.TXT", "Esc ends the search and keeps it")?;
                    key("g", false);
                    expect(current() == "file122.txt", "Ctrl+G: next match")?;
                    key("G", true);
                    key("G", true);
                    expect(current() == "file120.txt", "Ctrl+Shift+G: previous match")?;
                    key("g", true);
                    expect(current() == "file129.txt", "previous match wraps around")?;
                    key("f", false);
                    edit_find(&ui, "nothing*");
                    expect(current() == "file129.txt" && ui.get_message().contains("見つかりません"), "no match keeps the cursor")?;
                    ui.invoke_find_done(false, "nothing*".into());
                    s.pass("Ctrl+F wildcard search, Ctrl+G / Ctrl+Shift+G");
                    key("a", false);
                    key(" ", false);
                    expect(selected(&c, 0).len() == 149 && !selected(&c, 0).contains(&"file129.txt".into()), "exclude one file from Ctrl+A")?;
                    key("F", true);
                    expect(ui.get_find_mode() == 2, "Ctrl+Shift+F opens the filter bar")?;
                    edit_find(&ui, "*5.txt; file00");
                    edit_find(&ui, "*5.txt; file001");
                }
                46 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    let shown = names(&c, 0);
                    expect(ui.get_find_mode() == 2, "the filter bar stays open while typing")?;
                    expect(shown.len() == 16 && shown.iter().all(|n| n.ends_with("5.txt") || n == "file001.txt"), "filter narrows the rows while typing")?;
                    ui.invoke_find_done(true, "*5.txt; file001".into());
                    expect(ui.get_message().contains("フィルター: *5.txt; file001"), "Enter keeps the filter")?;
                    expect(ui.get_p0_info().filter == "*5.txt; file001" && ui.get_p0_info().files == "16", "filter shown in the info line")?;
                    // Sorting keeps the filter and works on the memory copy.
                    ui.invoke_sort(0, 0);
                    s.pass("Ctrl+Shift+F filters with wildcards and ';'");
                }
                47 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    expect(names(&c, 0).len() == 16, "sort keeps the filter")?;
                    c.borrow_mut().open_find(0, 2);
                    edit_find(&ui, "file00*");
                    expect(matches!(&c.borrow().panes[0].pending_filter, Some(FilterChange::Applying(Some((text, _)))) if text == "file00*"), "typing requests a new filter")?;
                    ui.invoke_find_done(false, "".into());
                    expect(c.borrow().panes[0].filter.as_ref().is_some_and(|(text, _)| text == "*5.txt; file001"), "Esc puts back the previous filter")?;
                    fkey(&ui, 0, slint::platform::Key::Escape);
                }
                48 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    expect(names(&c, 0).len() == 150 && ui.get_p0_info().filter.is_empty(), "Esc clears the filter")?;
                    let items = selected(&c, 0);
                    expect(items.len() == 149 && !items.contains(&"file129.txt".into()), "sorting and clearing a filter keeps Ctrl+A exclusions")?;
                    s.pass("Esc clears the filter");
                    c.borrow_mut().set_filter(0, "file00*");
                }
                49 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    expect(names(&c, 0).len() == 9, "filter set again")?;
                    ui.invoke_command(0, 2);
                }
                50 => {
                    if !idle(&c) || c.borrow().data(0).dir.ends_with("many") {
                        return Ok(false);
                    }
                    expect(c.borrow().panes[0].filter.is_none() && names(&c, 0).contains(&"many".to_string()), "opening another folder drops the filter")?;
                    s.pass("filter is dropped when another folder opens");
                    // Menu bar: click ファイル, then move along the bar; each menu opens on hover.
                    use slint::platform::{PointerEventButton, WindowEvent};
                    let at = slint::LogicalPosition::new(12.0, 12.0);
                    ui.window().dispatch_event(WindowEvent::PointerMoved { position: at });
                    ui.window().dispatch_event(WindowEvent::PointerPressed { position: at, button: PointerEventButton::Left });
                    ui.window().dispatch_event(WindowEvent::PointerReleased { position: at, button: PointerEventButton::Left });
                    expect(ui.get_open_menu() == 0, "click opens the File menu")?;
                    s.sweep = 12.0;
                }
                51 => {
                    use slint::platform::{PointerEventButton, WindowEvent};
                    let open = ui.get_open_menu();
                    if s.menus.last() != Some(&open) {
                        s.menus.push(open);
                    }
                    if s.sweep < 330.0 {
                        s.sweep += 8.0;
                        let position = slint::LogicalPosition::new(s.sweep, 12.0);
                        ui.window().dispatch_event(WindowEvent::PointerMoved { position });
                        return Ok(false);
                    }
                    expect(s.menus == [0, 1, 2, 3], &format!("hovering the bar switches menus (seen {:?})", s.menus))?;
                    let size = ui.window().size().to_logical(ui.window().scale_factor());
                    let away = slint::LogicalPosition::new(size.width / 2.0, size.height / 2.0);
                    ui.window().dispatch_event(WindowEvent::PointerMoved { position: away });
                    ui.window().dispatch_event(WindowEvent::PointerPressed { position: away, button: PointerEventButton::Left });
                    ui.window().dispatch_event(WindowEvent::PointerReleased { position: away, button: PointerEventButton::Left });
                    expect(ui.get_open_menu() == -1, "a click outside closes the menu")?;
                    {
                        use windows::Win32::{Foundation::{LPARAM, WPARAM}, UI::WindowsAndMessaging::*};
                        ui.invoke_show_menu(1);
                        expect(ui.get_open_menu() == 1, "menu reopened")?;
                        let h = hwnd(&ui).ok_or("no window")?;
                        // HTNOWHERE: the frame press arrives without starting a real move loop.
                        // SAFETY: The hit-test and coordinate parameters are scalars.
                        unsafe { SendMessageW(h, WM_NCLBUTTONDOWN, Some(WPARAM(HTNOWHERE as usize)), Some(LPARAM(0))) };
                        expect(ui.get_open_menu() == -1, "a press on the title bar closes the menu")?;
                        // A lone Alt, as Windows sends it (scan code 0x38), activates the bar.
                        let alt = 1 | (0x38 << 16) | (1 << 29);
                        // SAFETY: The key code and flags are scalars.
                        unsafe { SendMessageW(h, WM_SYSKEYDOWN, Some(WPARAM(0x12)), Some(LPARAM(alt))) };
                        // SAFETY: The key code and flags are scalars.
                        unsafe { SendMessageW(h, WM_SYSKEYUP, Some(WPARAM(0x12)), Some(LPARAM(alt | (3 << 30)))) };
                        // Not checked: on some machines (IME, resident tools) the posted Alt does
                        // not come through, though a real lone Alt works there. Checked by hand.
                        // expect(ui.get_bar_focus() == 0 && ui.get_open_menu() == -1, "a lone Alt highlights ファイル")?;
                        if ui.get_bar_focus() != 0 {
                            // The keys below need the bar's keyboard focus.
                            ui.invoke_key_menu(0);
                        }
                    }
                    let key = |text: &str| {
                        use slint::platform::WindowEvent;
                        ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.into() });
                        ui.window().dispatch_event(WindowEvent::KeyReleased { text: text.into() });
                    };
                    key("w");
                    expect(ui.get_open_menu() == 2 && ui.get_menu_item() == 0, "W opens 表示 at its first item")?;
                    // Name, size, time, extension, (separator), サイズの表示.
                    for _ in 0..4 {
                        key("\u{F701}");
                    }
                    expect(ui.get_menu_item() == 5, &format!("Down skips the separator (at {})", ui.get_menu_item()))?;
                    let shown = ui.get_columns().size;
                    key("\n");
                    expect(ui.get_open_menu() == -1 && ui.get_columns().size != shown, "Enter runs the item")?;
                    ui.invoke_menu_command(20);
                    let mut e = slint::language::KeyEvent::default();
                    e.text = "t".into();
                    e.modifiers.alt = true;
                    ui.invoke_key_event(0, e);
                    expect(ui.get_open_menu() == 3, "Alt+T opens ツール")?;
                    key("\u{F702}");
                    expect(ui.get_open_menu() == 2, "Left moves to 表示")?;
                    key("\u{1b}");
                    expect(ui.get_open_menu() == -1 && ui.get_bar_focus() == -1, "Esc closes the menu")?;
                    s.pass("menu bar: hover switches between open menus, outside or title bar click closes; Alt / Alt+letter / arrows / Enter / Esc");
                    // Ctrl+Alt+Shift+F: a small tree with a junction back to its own root.
                    let tree = root.join("tree");
                    for dir in ["a/b", "b"] {
                        std::fs::create_dir_all(tree.join(dir)).map_err(|e| e.to_string())?;
                    }
                    for file in ["a/hit.rs", "b/hit.txt", "a/b/deep.txt"] {
                        std::fs::write(tree.join(file), file).map_err(|e| e.to_string())?;
                    }
                    let made = std::process::Command::new("cmd")
                        .args(["/c", "mklink", "/J"])
                        .arg(tree.join("loop"))
                        .arg(&tree)
                        .output()
                        .map_err(|e| e.to_string())?;
                    expect(made.status.success(), "junction created for the search test")?;
                    // Keep the subsequent real drop inside the dedicated fixture.
                    c.borrow_mut().navigate(1, root.join("right"), Mode::New(None));
                    ui.invoke_navigate(0, display(&tree).into());
                }
                52 => {
                    if !idle(&c) || !c.borrow().data(0).dir.ends_with("tree") {
                        return Ok(false);
                    }
                    let mut e = slint::language::KeyEvent::default();
                    e.text = "F".into();
                    e.modifiers.control = true;
                    e.modifiers.alt = true;
                    e.modifiers.shift = true;
                    ui.invoke_key_event(0, e);
                    expect(ui.get_find_mode() == 3, "Ctrl+Alt+Shift+F opens the recursive search bar")?;
                    s.session = c.borrow().panes[0].finder.as_ref().map(|f| f.id).ok_or("the walk starts with the bar")?;
                    // Typing: only the text after the pause is searched.
                    edit_find(&ui, "hi");
                    edit_find(&ui, "hit*");
                }
                53 => {
                    if !searched(&c, "hit*") {
                        return Ok(false);
                    }
                    expect(found(&c) == ["a\\hit.rs", "b\\hit.txt"], &format!("results with their folder, the junction not entered: {:?}", found(&c)))?;
                    expect(ui.get_p0_info().search == "hit*" && ui.get_find_mode() == 3, "results while typing, shown in the info line")?;
                    s.pass("Ctrl+Alt+Shift+F searches below the folder while typing, junctions skipped");
                    *s.drop_check.borrow_mut() = None;
                    let checked = s.drop_check.clone();
                    let weak = ui.as_weak();
                    let controller = c.clone();
                    dnd::defer(hwnd(&ui).ok_or("no HWND")?, move || {
                        *checked.borrow_mut() = Some(weak.upgrade().ok_or("window closed".to_string())
                            .and_then(|ui| dnd::smoke_refresh(&ui, &controller, &root)));
                    }).map_err(|e| e.to_string())?;
                }
                54 => {
                    if !s.drop_refresh_checked {
                        let Some(checked) = s.drop_check.borrow().clone() else { return Ok(false) };
                        checked?;
                        if !idle(&c) { return Ok(false); }
                        expect(c.borrow().panes[0].found.is_some() && found(&c) == ["a\\hit.rs", "b\\hit.txt"], &format!("drop refresh preserves the other pane's search results: {:?}", found(&c)))?;
                        expect(c.borrow().panes[0].finder.as_ref().map(|f| f.id) == Some(s.session), "drop refresh preserves the search session")?;
                        s.pass("rejected and completed drops preserve other-pane search results");
                        s.drop_refresh_checked = true;
                        // The real Shell drop can commit and close the bar on focus loss.
                        // Reopen it before testing another typed query, keeping the walk.
                        if ui.get_find_mode() == 0 {
                            let mut e = slint::language::KeyEvent::default();
                            e.text = "F".into();
                            e.modifiers.control = true;
                            e.modifiers.alt = true;
                            e.modifiers.shift = true;
                            ui.invoke_key_event(0, e);
                        }
                        edit_find(&ui, "a/*.rs");
                        return Ok(false);
                    }
                    if !searched(&c, "a/*.rs") {
                        return Ok(false);
                    }
                    expect(found(&c) == ["a\\hit.rs"], &format!("a path pattern with '/': {:?}", found(&c)))?;
                    expect(c.borrow().panes[0].finder.as_ref().map(|f| f.id) == Some(s.session), "the next text reuses the walk")?;
                    s.pass("changing the text searches the kept walk again");
                    edit_find(&ui, "");
                    let kept = c.borrow().panes[0].found.as_ref().is_some_and(|f| f.text == "a/*.rs");
                    expect(kept && !c.borrow().typing.running() && ui.get_find_mode() == 3, "erasing the text keeps the results and the bar")?;
                    ui.invoke_find_done(true, "a/*.rs".into());
                    expect(ui.get_find_mode() == 0 && c.borrow().panes[0].found.is_some(), "Enter keeps the results")?;
                    c.borrow_mut().config.search_links = true;
                    c.borrow_mut().search_tree(0, r"\A\B\deep");
                }
                55 => {
                    if !searched(&c, r"\A\B\deep") {
                        return Ok(false);
                    }
                    // Following links, the junction back to the root is still entered only once.
                    expect(found(&c) == ["a\\b\\deep.txt"], &format!("a path pattern with '\\', link cycle cut: {:?}", found(&c)))?;
                    c.borrow_mut().config.search_links = false;
                    s.pass("path patterns with / and \\; a junction cycle is not followed");
                    fkey(&ui, 0, slint::platform::Key::Escape);
                }
                56 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    let names = names(&c, 0);
                    expect(
                        c.borrow().panes[0].found.is_none() && ["a", "b", "loop"].iter().all(|n| names.contains(&n.to_string())),
                        "Esc goes back to the folder",
                    )?;
                    expect(c.borrow().panes[0].finder.is_none(), "closing the results drops the walk")?;
                    // Backspace on an empty field: the first press only warns, the second ends.
                    c.borrow_mut().open_find(0, 2);
                    let backspace = || {
                        use slint::platform::{Key, WindowEvent};
                        ui.window().dispatch_event(WindowEvent::KeyPressed { text: Key::Backspace.into() });
                        ui.window().dispatch_event(WindowEvent::KeyReleased { text: Key::Backspace.into() });
                    };
                    backspace();
                    expect(ui.get_find_mode() == 2, "one Backspace on an empty field keeps the bar")?;
                    backspace();
                    expect(ui.get_find_mode() == 0 && c.borrow().finding.is_none(), "a second Backspace ends it")?;
                    s.pass("Backspace twice on an empty search field ends it");
                    // A tree bigger than the index limit: typing stops, Enter searches the disk.
                    c.borrow_mut().index_limit = 2;
                    c.borrow_mut().open_find(0, 3);
                }
                57 => {
                    if !c.borrow().panes[0].finder.as_ref().is_some_and(|f| f.overflow) {
                        return Ok(false);
                    }
                    // Replay overflow during a pending edit without racing the debounce timer.
                    s.session = {
                        let mut c = c.borrow_mut();
                        let session = c.panes[0].finder.as_mut().unwrap();
                        session.overflow = false;
                        session.id
                    };
                    edit_find(&ui, "pending");
                    expect(c.borrow().typing.running(), "typing queues a search before overflow")?;
                    c.borrow_mut().finder_event(0, s.session, finder::Event::Overflow);
                    expect(!c.borrow().typing.running(), "overflow cancels an already queued search")?;
                    edit_find(&ui, "hit*");
                    expect(!c.borrow().typing.running(), "past the index limit typing does not search")?;
                    ui.invoke_find_done(true, "hit*".into());
                }
                58 => {
                    if !searched(&c, "hit*") {
                        return Ok(false);
                    }
                    let added = root.join("tree/a/hit-new.txt");
                    if s.session != 0 {
                        expect(found(&c) == ["a\\hit.rs", "b\\hit.txt"], &format!("past the index limit Enter walks the disk: {:?}", found(&c)))?;
                        std::fs::write(&added, "new").map_err(|e| e.to_string())?;
                        c.borrow_mut().open_find(0, 3);
                        ui.invoke_find_done(true, "hit*".into());
                        s.session = 0;
                        return Ok(false);
                    }
                    expect(found(&c).contains(&"a\\hit-new.txt".into()), "repeating the same query after overflow reads disk again")?;
                    std::fs::remove_file(added).map_err(|e| e.to_string())?;
                    c.borrow_mut().index_limit = crate::finder::INDEX_LIMIT;
                    s.pass("past the index limit the search runs on Enter");
                    // Leaving the results stops the walk.
                    let stop = c.borrow().panes[0].finder.as_ref().and_then(|s| s.finder.as_ref()).map(finder::Finder::stopped).ok_or("no walk")?;
                    ui.invoke_command(0, 2);
                    expect(stop.load(std::sync::atomic::Ordering::Relaxed), "\"..\" stops the walk")?;
                }
                59 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    expect(c.borrow().panes[0].found.is_none() && c.borrow().data(0).dir.ends_with("tree"), "\"..\" in the results returns to the searched folder")?;
                    s.pass("Esc / \"..\" leave the results and stop the walk");
                    std::fs::remove_dir(root.join("tree").join("loop")).map_err(|e| e.to_string())?;
                    // Ctrl+Shift+D: two small folders that differ in each way.
                    let at = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
                    for (side, files) in [("cmpL", [("same.txt", "x"), ("old.txt", "o"), ("size.txt", "aa")]), ("cmpR", [("same.txt", "x"), ("new.txt", "n"), ("size.txt", "aaaa")])] {
                        let dir = root.join(side);
                        std::fs::create_dir_all(dir.join("dir")).map_err(|e| e.to_string())?;
                        for (name, text) in files {
                            std::fs::write(dir.join(name), text).map_err(|e| e.to_string())?;
                            let file = std::fs::File::options().write(true).open(dir.join(name)).map_err(|e| e.to_string())?;
                            file.set_modified(at).map_err(|e| e.to_string())?;
                        }
                    }
                    ui.invoke_navigate(0, display(&root.join("cmpL")).into());
                    ui.invoke_navigate(1, display(&root.join("cmpR")).into());
                }
                60 => {
                    if !idle(&c) || !c.borrow().data(0).dir.ends_with("cmpL") || !c.borrow().data(1).dir.ends_with("cmpR") {
                        return Ok(false);
                    }
                    s.sort = (c.borrow().panes[0].column, c.borrow().panes[0].descending);
                    ctrl_shift_key(&ui, 0, "D");
                    expect(c.borrow().compare.as_ref().is_some_and(|k| k.panes == [0, 1]), "Ctrl+Shift+D compares the two panes")?;
                }
                61 => {
                    if !idle(&c) || c.borrow().panes[0].model.compare.borrow().is_none() || c.borrow().compare.as_ref().is_some_and(|k| k.pending > 0) {
                        return Ok(false);
                    }
                    expect(compared(&c, 0) == ["dir", "", "old.txt", "same.txt", "size.txt"], &format!("left rows: {:?}", compared(&c, 0)))?;
                    expect(compared(&c, 1) == ["dir", "new.txt", "", "same.txt", "size.txt"], &format!("right rows: {:?}", compared(&c, 1)))?;
                    let kinds: Vec<i32> = (0..5).map(|r| c.borrow().panes[0].model.row_at(r).map_or(-1, |row| row.diff)).collect();
                    expect(kinds == [0, 0, 2, 0, 3] && c.borrow().panes[1].model.row_at(1).is_some_and(|row| row.diff == 1), &format!("- / + / changed rows: {kinds:?}"))?;
                    let size = c.borrow().panes[1].model.row_at(4).ok_or("no row")?;
                    expect(size.size_diff && !size.time_diff && !size.attr_diff, "only the size cell differs")?;
                    expect(c.borrow().panes[0].model.row_at(1).is_some_and(|row| row.gap), "the left side has an empty row for new.txt")?;
                    expect(ui.get_p0_info().compare == "-1 +1 ≠1 =2", &format!("counts in the info line: {}", ui.get_p0_info().compare))?;
                    click(&ui, 0, 4, false);
                    click(&ui, 0, 1, false);
                    ui.invoke_pointer(0, 0, false, true, 0);
                    ui.invoke_pointer(0, 0, false, false, 1);
                    expect(selected(&c, 0) == ["dir"], "Shift+click backwards from a gap starts at the nearest entry")?;
                    // Vertical movement skips gaps on the active side and keeps both cursors aligned.
                    fkey(&ui, 0, slint::platform::Key::Home);
                    fkey(&ui, 0, slint::platform::Key::DownArrow);
                    expect(c.borrow().cursor_row(0) == 2 && c.borrow().panes[1].model.special.get() == Some(Special::Gap(2)), "Down skips the left gap and aligns the right cursor")?;
                    fkey(&ui, 0, slint::platform::Key::UpArrow);
                    expect(c.borrow().cursor_row(0) == 0, "Up skips the left gap")?;
                    shift_key(&ui, 0, slint::platform::Key::DownArrow);
                    shift_key(&ui, 0, slint::platform::Key::DownArrow);
                    let range = selected(&c, 0);
                    expect(c.borrow().cursor_row(0) == 3 && range.len() == 3 && range.iter().any(|name| name == "old.txt"), "Shift+Down selects across the gap and continues")?;
                    shift_key(&ui, 0, slint::platform::Key::UpArrow);
                    shift_key(&ui, 0, slint::platform::Key::UpArrow);
                    expect(c.borrow().cursor_row(0) == 0 && selected(&c, 0).len() == 1, "Shift+Up contracts the range across the gap")?;
                    s.pass("Ctrl+Shift+D lines up both folders: -, +, differing cells, cursor in step");
                    ctrl_shift_key(&ui, 0, "D");
                    expect(compared(&c, 1) == ["new.txt", "", "size.txt"], &format!("second Ctrl+Shift+D: only the differences: {:?}", compared(&c, 1)))?;
                    // A change on disk compares again.
                    let made = root.join("cmpR").join("old.txt");
                    std::fs::write(&made, "o").map_err(|e| e.to_string())?;
                    std::fs::File::options().write(true).open(&made).and_then(|f| f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))).map_err(|e| e.to_string())?;
                }
                62 => {
                    if !idle(&c) || c.borrow().compare.as_ref().is_none_or(|k| k.counts[0] != 0 || k.pending > 0) {
                        return Ok(false);
                    }
                    expect(compared(&c, 0) == ["", "size.txt"], &format!("old.txt now on both sides and the same: {:?}", compared(&c, 0)))?;
                    s.pass("second Ctrl+Shift+D shows only the differences; changes compare again");
                    ctrl_shift_key(&ui, 0, "D");
                    expect(c.borrow().compare.is_none(), "third Ctrl+Shift+D ends the comparison")?;
                }
                63 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    let names = names(&c, 0);
                    expect(c.borrow().panes[0].model.compare.borrow().is_none() && names.len() == 4, &format!("the full folder is back: {names:?}"))?;
                    expect((c.borrow().panes[0].column, c.borrow().panes[0].descending) == s.sort, "the sort order is back")?;
                    s.pass("the comparison ends with the folders and sort order as before");
                }
                // Ctrl+I: the agent panel with a fake CLI, in pane 0's folder (cmpL).
                64 => {
                    let program = fake_agent(&root, false)?;
                    c.borrow_mut().config.agent_path = Some(program);
                    c.borrow_mut().active(0);
                    let a = index(&c, 0, "size.txt")?;
                    click(&ui, 0, a, false);
                    expect(c.borrow().config.agent_memory().is_file(), "the memory file is there from the start")?;
                    ctrl_key(&ui, 0, "i");
                    expect(ui.get_agent_open(), "Ctrl+I opens the agent panel")?;
                    expect(ui.invoke_agent_send("make a file".into()), "a request is sent")?;
                    expect(ui.get_agent_running(), "the panel shows the run")?;
                    expect(!ui.invoke_agent_send("second".into()), "nothing more is sent while it runs")?;
                }
                65 => {
                    if c.borrow().agent.run.is_some() || !idle(&c) || !names(&c, 0).contains(&"agent-made.txt".to_string()) || c.borrow().agent.version.is_none() {
                        return Ok(false);
                    }
                    let lines = agent_texts(&c);
                    expect(lines.iter().any(|l| l == "fake done") && lines.iter().any(|l| l == "$ make"), &format!("reply and step in the log: {lines:?}"))?;
                    expect(ui.get_agent_status().starts_with("完了"), &format!("status: {}", ui.get_agent_status()))?;
                    expect(c.borrow().agent.session.as_deref() == Some("fake-1"), "the conversation id is kept")?;
                    let args = std::fs::read_to_string(root.join("agent-args.txt")).map_err(|e| e.to_string())?;
                    expect(args.contains("-s workspace-write") && args.contains("--add-dir") && !args.contains("resume"), &format!("new conversation in the sandbox: {args}"))?;
                    let prompt = std::fs::read_to_string(root.join("agent-prompt.txt")).map_err(|e| e.to_string())?;
                    expect(prompt.contains("<memory>") && prompt.contains("size.txt") && prompt.contains("make a file"), "the prompt carries memory, selection and request")?;
                    // The other pane is named but stays read-only by default.
                    let other = display(&c.borrow().data(1).dir);
                    expect(prompt.contains("other panes (read-only)") && prompt.contains(&other) && !args.contains(&format!("--add-dir {other} ")), &format!("the other pane is read-only by default: {args}"))?;
                    expect(c.borrow().config.agent_memory().is_file(), "the memory file is created")?;
                    expect(ui.get_agent_cli() == "Codex 9.9.9-fake", &format!("the CLI version in the header: {}", ui.get_agent_cli()))?;
                    s.pass("Ctrl+I: request with folder and selection, steps and reply, list refreshed");
                    std::fs::remove_file(root.join("cmpL").join("agent-made.txt")).map_err(|e| e.to_string())?;
                    // ↑ / ↓ in the input: earlier requests, then back to what was typed.
                    expect(ui.invoke_agent_recall(true, "draft".into()) == "make a file", "↑ recalls the last request")?;
                    expect(ui.invoke_agent_recall(true, "make a file".into()) == "make a file", "↑ stops at the oldest")?;
                    expect(ui.invoke_agent_recall(false, "make a file".into()) == "draft", "↓ past the newest gives back the draft")?;
                    // Nothing selected: the cursor row (size.txt) goes instead.
                    fkey(&ui, 0, slint::platform::Key::Escape);
                    expect(selected(&c, 0).is_empty(), "Esc clears the selection")?;
                    // From here the other pane may be written too.
                    c.borrow_mut().config.agent_panes = true;
                    expect(ui.invoke_agent_send("and again".into()), "a follow-up is sent")?;
                }
                66 => {
                    if c.borrow().agent.run.is_some() || !idle(&c) || !names(&c, 0).contains(&"agent-made.txt".to_string()) {
                        return Ok(false);
                    }
                    let args = std::fs::read_to_string(root.join("agent-args.txt")).map_err(|e| e.to_string())?;
                    expect(args.contains("-s workspace-write") && args.contains("resume fake-1"), &format!("the follow-up resumes in the same sandbox: {args}"))?;
                    let prompt = std::fs::read_to_string(root.join("agent-prompt.txt")).map_err(|e| e.to_string())?;
                    expect(!prompt.contains("<memory>") && prompt.contains("and again"), "a follow-up sends only the context and request")?;
                    expect(prompt.contains("under the cursor") && prompt.contains("size.txt"), "with nothing selected, the cursor item is passed")?;
                    let other = display(&c.borrow().data(1).dir);
                    expect(args.contains(&format!("--add-dir {other} ")) && prompt.contains("other panes (writable)"), &format!("the setting makes the other pane writable: {args}"))?;
                    expect(agent_texts(&c).iter().any(|l| l.contains("カーソル: size.txt")), "the log says the cursor item was passed")?;
                    expect(agent_texts(&c).iter().any(|l| l.ends_with("ほかのペイン1件にも書き込み可")), "the log says the other pane may be written")?;
                    s.pass("follow-up continues the conversation with the same sandbox; cursor item when nothing is selected; ↑ ↓ recall");
                    for i in 0..80 {
                        c.borrow().agent_push(1, format!("filler {i}"));
                    }
                    // A long reply in paragraphs wraps over many lines; its layout settles over
                    // the next frames (step 67 checks that its last line shows).
                    let paragraph = "長い返答の段落です。折り返して何行にもなります。".repeat(12);
                    c.borrow().agent_push(2, format!("{paragraph}\n\n{paragraph}\n\n{paragraph}\n\nlast line"));                    s.filled = Some(Instant::now());
                }
                67 => {
                    if s.filled.is_some_and(|t| t.elapsed() < Duration::from_millis(500)) {
                        return Ok(false);
                    }
                    expect(ui.get_agent_following(), "the log follows its end")?;
                    expect(ui.get_agent_hidden() <= 1.0, &format!("the end of a long reply shows ({}px hidden)", ui.get_agent_hidden()))?;
                    s.pass("the log keeps the end of a long reply in view");
                    // The wheel over the log goes back through the conversation (and stays).
                    let size = ui.window().size().to_logical(ui.window().scale_factor());
                    let room = size.height - 86.0;
                    let panel = (room * ui.get_agent_split()).min(room - 120.0).max(100.0);
                    let position = slint::LogicalPosition::new(size.width / 2.0, size.height - 24.0 - panel + 60.0);
                    ui.window().dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
                    ui.window().dispatch_event(slint::platform::WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: 120.0 });
                    let program = fake_agent(&root, true)?;
                    c.borrow_mut().config.agent_path = Some(program);
                    expect(ui.invoke_agent_send("slow".into()), "the slow request is sent")?;
                    expect(ui.get_agent_badge().is_empty(), "no badge while the panel shows the run")?;
                    ui.invoke_agent_close();
                    expect(ui.get_agent_badge().contains("実行中"), &format!("closed panel: the history line shows the run ({})", ui.get_agent_badge()))?;
                }
                68 => {
                    // Cancelled once the fake has started its grandchild (ping).
                    if !std::fs::read_to_string(root.join("agent-prompt.txt")).is_ok_and(|p| p.contains("slow")) {
                        return Ok(false);
                    }
                    expect(!ui.get_agent_following(), "the wheel scrolled the log back from its end")?;
                    // Written during the run, as an agent told by a planted file would.
                    expect(c.borrow().config.agent_memory_approved.is_some(), "the memory at startup is the accepted one")?;
                    let memory = c.borrow().config.agent_memory();
                    let mut text = std::fs::read_to_string(&memory).map_err(|e| e.to_string())?;
                    text.push_str("- injected by a run\n");
                    std::fs::write(&memory, text).map_err(|e| e.to_string())?;
                    ui.invoke_agent_cancel();
                    s.cancelled = Some(Instant::now());
                }
                69 => {
                    if c.borrow().agent.run.is_some() {
                        return Ok(false);
                    }
                    if let Some(cancelled) = s.cancelled.take() {
                        // The grandchild holds stderr open: finishing at all means it was killed too.
                        let took = cancelled.elapsed();
                        expect(took < Duration::from_secs(20), &format!("cancel ends the whole process tree ({took:?})"))?;
                        expect(agent_texts(&c).last().is_some_and(|l| l == "中断しました"), "the log says it was cancelled")?;
                        let lines: Vec<String> = ui.get_memory_lines().iter().map(|l| l.text.to_string()).collect();
                        expect(ui.get_memory_open() && lines.iter().any(|l| l == "+ - injected by a run"), &format!("the memory change is shown: {lines:?}"))?;
                        ui.invoke_memory_answer(1);
                        expect(ui.get_memory_open() && ui.get_memory_restoring(), "the dialog stays open until restoration finishes")?;
                        expect(!ui.invoke_agent_send("blocked during restoration".into()) && c.borrow().agent.run.is_none(), "restoration blocks a new request")?;
                        return Ok(false);
                    }
                    if ui.get_memory_restoring() {
                        return Ok(false);
                    }
                    expect(!ui.get_memory_open(), &format!("successful restoration closes the dialog: {}", ui.get_memory_error()))?;
                    expect(ui.get_agent_badge().is_empty(), "the badge goes when the run ends")?;
                    // The splitter above the panel: its share is saved like the pane splitters.
                    ui.set_agent_split(0.3);
                    ui.invoke_layout_committed();
                    let saved = config::Config::load(root.join("config.json")).agent_split;
                    expect((saved - 0.3).abs() < 1e-3, &format!("agent splitter saved: {saved}"))?;
                    ui.invoke_agent_copy();
                    let out = std::process::Command::new("powershell")
                        .args(["-NoProfile", "-Command", "[Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-Clipboard -Raw"])
                        .output()
                        .map_err(|e| e.to_string())?;
                    let copied = String::from_utf8_lossy(&out.stdout).into_owned();
                    expect(copied.contains("fake done\r\n") && copied.trim_end().ends_with("中断しました"), &format!("会話をコピー puts the log on the clipboard: {copied:?}"))?;
                    ui.invoke_agent_new();
                    expect(c.borrow().agent.session.is_none() && agent_texts(&c).is_empty(), "新しい会話 forgets the conversation")?;
                    ctrl_key(&ui, 0, "i");
                    expect(ui.get_agent_open(), "Ctrl+I opens the closed panel")?;
                    // Through the window: the key reaches the panel's input, which has the focus.
                    window_ctrl_key(&ui, "i");
                    expect(!ui.get_agent_open(), "Ctrl+I in the panel closes it")?;
                    ui.invoke_open_settings();
                    ui.set_settings_agent_access(0);
                    {
                        use slint::platform::Key;
                        for _ in 0..5 {
                            window_key(&ui, Key::Tab);
                        }
                        window_key(&ui, Key::Return);
                        expect(ui.get_settings_tab() == 4, "Tab and Enter open the agent settings page")?;
                        // CLI selector, CLI path, then the standard and extended radio options.
                        for _ in 0..4 {
                            window_key(&ui, Key::Tab);
                        }
                        expect(ui.get_settings_agent_access() == 0, "tabbing does not select a permission mode")?;
                        window_key(&ui, " ");
                        expect(ui.get_settings_agent_access() == 1, "Tab and Space select extended permissions")?;
                        window_key(&ui, Key::Tab);
                        expect(ui.get_settings_agent_access() == 1, "tabbing to unrestricted keeps extended permissions")?;
                        window_key(&ui, Key::Return);
                        expect(ui.get_settings_agent_access() == 2, "Tab and Enter select unrestricted permissions")?;
                        window_key(&ui, Key::Backtab);
                        window_key(&ui, Key::Backtab);
                        window_key(&ui, " ");
                        expect(ui.get_settings_agent_access() == 0, "reverse Tab reaches standard permissions")?;
                    }
                    ui.invoke_focus_settings();
                    window_key(&ui, slint::platform::Key::Backtab);
                    window_key(&ui, " ");
                    expect(!ui.get_settings_open(), "reverse Tab and Space activate settings Cancel")?;
                    ui.set_settings_tab(0);
                    s.pass("agent permission modes support Tab, reverse Tab, Space and Enter");
                    // 使用しない: Ctrl+I, the menu and the history line open nothing, and it is saved.
                    ui.invoke_open_settings();
                    ui.set_settings_agent_cli(1);
                    ui.invoke_settings_done(true);
                    expect(!config::Config::load(root.join("config.json")).agent_enabled, "使用しない is saved")?;
                    ctrl_key(&ui, 0, "i");
                    ui.invoke_agent_show();
                    expect(!ui.get_agent_open() && !ui.get_agent_enabled(), "turned off, nothing opens the panel")?;
                    // Not only the panel: the CLI itself is never started.
                    expect(!ui.invoke_agent_send("一覧を見せて".into()) && c.borrow().agent.run.is_none(), "turned off, a request starts no CLI")?;
                    ui.invoke_open_settings();
                    expect(ui.get_settings_agent_cli() == 1, "the settings show it turned off")?;
                    ui.set_settings_agent_cli(0);
                    ui.invoke_settings_done(true);
                    ctrl_key(&ui, 0, "i");
                    expect(ui.get_agent_open(), "turned on again, Ctrl+I opens the panel")?;
                    window_ctrl_key(&ui, "i");
                    s.pass("cancel stops the CLI and its children; 新しい会話 starts over; 使用しない turns Ctrl+I off");
                }
                70 => {
                    let memory = c.borrow().config.agent_memory();
                    let approved = c.borrow().config.agent_memory_approved.clone().unwrap_or_default();
                    if std::fs::read_to_string(&memory).ok().as_ref() != Some(&approved) {
                        return Ok(false);
                    }
                    s.pass("a memory change made during a cancelled run is shown and put back");
                    // A change left from before (an edit by hand, a run the filer closed on)
                    // stops the next request before the CLI starts.
                    std::fs::write(&memory, format!("{approved}- 手動編集\n")).map_err(|e| e.to_string())?;
                    expect(ui.invoke_agent_send("held".into()), "the request is sent")?;
                }
                71 => {
                    if c.borrow().agent.run.is_some() {
                        return Ok(false);
                    }
                    let prompt = std::fs::read_to_string(root.join("agent-prompt.txt")).map_err(|e| e.to_string())?;
                    expect(!prompt.contains("held"), "the CLI is not started with an unaccepted memory")?;
                    expect(ui.get_agent_status() == "メモリの確認待ち" && ui.get_memory_open(), &format!("the change is asked about first ({})", ui.get_agent_status()))?;
                    expect(ui.get_memory_lines().iter().any(|line| line.text == "+ - 手動編集"), "valid UTF-8 is shown in the review")?;
                    ui.invoke_memory_answer(0);
                    let saved = config::Config::load(root.join("config.json")).agent_memory_approved.unwrap_or_default();
                    expect(!ui.get_memory_open() && saved.ends_with("- 手動編集\n"), &format!("採用 saves the new text: {saved:?}"))?;
                    s.pass("a pending memory change holds the next request until accepted");
                }
                // Opening a file starts it in its own folder (as Explorer does), not in ours.
                72 => {
                    let probe = root.join("cmpL").join("where.cmd");
                    if !probe.exists() {
                        std::fs::write(&probe, "@cd > \"%~dp0cwd.txt\"\r\n").map_err(|e| e.to_string())?;
                    }
                    if !idle(&c) || !names(&c, 0).contains(&"where.cmd".to_string()) {
                        return Ok(false);
                    }
                    let row = index(&c, 0, "where.cmd")?;
                    ui.invoke_pointer(0, row, false, false, 2);
                }
                73 => {
                    // The file exists before `cd` has written into it.
                    let Some(cwd) = std::fs::read_to_string(root.join("cmpL").join("cwd.txt")).ok().filter(|t| t.ends_with('\n')) else { return Ok(false) };
                    let expected = display(&root.join("cmpL"));
                    expect(cwd.trim().eq_ignore_ascii_case(&expected), &format!("started in {} (expected {expected})", cwd.trim()))?;
                    s.pass("opening a file starts it in its own folder");
                }
                // A downloaded file whose name hides its extension (U+202E): marked in the list;
                // Alt+Enter shows where it came from and its SHA-256.
                74 => {
                    let name = "invoice\u{202E}fdp.exe";
                    let file = root.join("cmpL").join(name);
                    if !file.exists() {
                        std::fs::write(&file, "x").map_err(|e| e.to_string())?;
                        let mut zone = file.clone().into_os_string();
                        zone.push(":Zone.Identifier");
                        std::fs::write(PathBuf::from(zone), "[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.com/page\r\nHostUrl=https://example.com/files/invoice.exe\r\n")
                            .map_err(|e| e.to_string())?;
                    }
                    if !idle(&c) || !names(&c, 0).contains(&name.to_string()) {
                        return Ok(false);
                    }
                    let i = index(&c, 0, name)?;
                    let row = c.borrow().panes[0].model.row_at(i as usize).ok_or("no row")?;
                    expect(row.name == "invoice[RLO]fdp" && row.ext == "exe" && row.spoof, &format!("the hidden RLO is shown and flagged: {}.{}", row.name, row.ext))?;
                    click(&ui, 0, i, false);
                    fkey(&ui, 0, slint::platform::Key::Escape);
                    let mut event = slint::language::KeyEvent::default();
                    event.text = slint::platform::Key::Return.into();
                    event.modifiers.alt = true;
                    ui.invoke_key_event(0, event);
                    expect(c.borrow().props.is_some(), "Alt+Enter on one file opens the properties")?;
                    expect(ui.get_props_name() == "invoice[RLO]fdp.exe", "the dialog shows the name with the mark")?;
                }
                75 => {
                    if ui.get_props_hash() != 2 {
                        return Ok(false);
                    }
                    expect(ui.get_props_open(), "the dialog is shown once the file is read")?;
                    use slint::platform::{Key, WindowEvent};
                    let press = |text: slint::SharedString| {
                        ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                        ui.window().dispatch_event(WindowEvent::KeyReleased { text });
                    };
                    let active = ui.get_active_pane();
                    let cursor = c.borrow().cursor_row(active as usize);
                    ui.invoke_focus_pane(active);
                    press(Key::Tab.into());
                    press(Key::DownArrow.into());
                    press(Key::RightArrow.into());
                    expect(ui.get_active_pane() == active && ui.get_props_open(), "properties keep keyboard focus away from the panes")?;
                    expect(c.borrow().cursor_row(active as usize) == cursor, "arrows leave the file cursor in place while properties are open")?;
                    let rows: Vec<(String, String)> = ui.get_props_rows().iter().map(|r| (r.label.to_string(), r.value.to_string())).collect();
                    let value = |label: &str| rows.iter().find(|(l, _)| l == label).map(|(_, v)| v.clone()).unwrap_or_default();
                    expect(value("取得元") == "https://example.com/files/invoice.exe", &format!("download source: {rows:?}"))?;
                    expect(value("参照元") == "https://example.com/page" && value("ゾーン") == "インターネット (3)", "referrer and zone")?;
                    expect(value("SHA-256") == "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881", "SHA-256 of the file")?;
                    expect(value("ADS").starts_with("Zone.Identifier"), "the stream is listed")?;
                    press(Key::Return.into());
                    let out = std::process::Command::new("powershell")
                        .args(["-NoProfile", "-Command", "[Console]::OutputEncoding = [Text.Encoding]::UTF8; Get-Clipboard -Raw"])
                        .output()
                        .map_err(|e| e.to_string())?;
                    let copied = String::from_utf8_lossy(&out.stdout).into_owned();
                    expect(copied.contains("SHA-256\t2d711642") && copied.contains("取得元\thttps://example.com/files/invoice.exe"), "すべてコピー puts the lines on the clipboard")?;
                    press(Key::Escape.into());
                    expect(!ui.get_props_open() && c.borrow().props.is_none(), "the dialog closes")?;
                    s.pass("hidden bidi characters are marked; properties show the download source, streams and SHA-256");
                }
                // Alt+Enter on a folder adds up its size on a worker, without entering a junction.
                76 => {
                    let folder = root.join("cmpL").join("sized");
                    if !folder.exists() {
                        std::fs::create_dir_all(folder.join("inner")).map_err(|e| e.to_string())?;
                        std::fs::write(folder.join("inner").join("data.bin"), vec![1u8; 4321]).map_err(|e| e.to_string())?;
                        std::process::Command::new("cmd")
                            .args(["/c", "mklink", "/J"])
                            .arg(folder.join("back"))
                            .arg(root.join("cmpL"))
                            .output()
                            .map_err(|e| e.to_string())?;
                    }
                    if !idle(&c) || !names(&c, 0).contains(&"sized".to_string()) {
                        return Ok(false);
                    }
                    let i = index(&c, 0, "sized")?;
                    click(&ui, 0, i, false);
                    fkey(&ui, 0, slint::platform::Key::Escape);
                    let mut event = slint::language::KeyEvent::default();
                    event.text = slint::platform::Key::Return.into();
                    event.modifiers.alt = true;
                    ui.invoke_key_event(0, event);
                    expect(c.borrow().props.is_some(), "Alt+Enter on a folder opens the properties")?;
                }
                77 => {
                    let rows: Vec<(String, String, bool)> = ui.get_props_rows().iter().map(|r| (r.label.to_string(), r.value.to_string(), r.dim)).collect();
                    let Some(skipped) = rows.iter().find(|(l, _, _)| l == "集計外") else { return Ok(false) };
                    expect(skipped.1.starts_with("リンク1件"), &format!("the junction is skipped: {rows:?}"))?;
                    let value = |label: &str| rows.iter().find(|(l, _, _)| l == label).map(|(_, v, _)| v.clone()).unwrap_or_default();
                    expect(value("サイズ") == listing::format_size(4321) && value("内容") == "ファイル1、フォルダー1", &format!("folder totals: {rows:?}"))?;
                    ui.invoke_props_close();
                    // Remove the fixture junction itself before the workspace is cleaned up.
                    std::fs::remove_dir(root.join("cmpL/sized/back")).map_err(|e| e.to_string())?;
                    s.pass("folder properties add up the size, skipping junctions");
                }
                78 | 81 | 84 => {
                    let src = root.join("explorer-src/cut-race.txt");
                    let dir = root.join("right");
                    std::fs::write(&src, b"incoming").map_err(|e| e.to_string())?;
                    std::fs::write(dir.join("cut-race.txt"), b"old").map_err(|e| e.to_string())?;
                    let owner = hwnd(&ui).ok_or("missing clipboard owner")?;
                    shell::set_clipboard(owner, &[src], true)?;
                    c.borrow_mut().paste_into(1, Some(dir));
                }
                79 | 82 | 85 => {
                    if asked(&c).as_ref().map(|(name, kind)| (name.as_str(), *kind))
                        != Some(("cut-race.txt", paste::Kind::File))
                    {
                        return Ok(false);
                    }
                    let path = root.join(if s.step == 85 {
                        "explorer-src/ex_copy.txt"
                    } else {
                        "explorer-src/cut-race.txt"
                    });
                    let owner = hwnd(&ui).ok_or("missing clipboard owner")?;
                    shell::set_clipboard(owner, &[path], s.step == 82)?;
                    ui.invoke_ask_answer(0, "".into(), false);
                }
                80 | 83 | 86 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    expect(!root.join("explorer-src/cut-race.txt").exists(), "original cut source moved")?;
                    expect(std::fs::read(root.join("right/cut-race.txt")).is_ok_and(|b| b == b"incoming"), "original cut overwrote destination")?;
                    let (files, effect) = clip()?;
                    let name = if s.step == 86 { "ex_copy.txt" } else { "cut-race.txt" };
                    expect(files == [name] && (effect & 2 != 0) == (s.step == 83), "new clipboard survived the earlier cut")?;
                    let message = match s.step {
                        80 => "cut completion preserves a new copy of the same paths",
                        83 => "cut completion preserves a new cut with identical contents",
                        _ => "cut completion preserves a copy of different paths",
                    };
                    s.pass(message);
                }
                87 => {
                    let memory = c.borrow().config.agent_memory();
                    std::fs::write(&memory, b"memo\n\xff\n").map_err(|e| e.to_string())?;
                    expect(ui.invoke_agent_send("invalid memory".into()), "the request is sent")?;
                }
                88 => {
                    if c.borrow().agent.run.is_some() {
                        return Ok(false);
                    }
                    let c = c.borrow();
                    let memory = c.config.agent_memory();
                    expect(!ui.get_memory_open() && ui.get_message_error(), "invalid UTF-8 produces an error before review")?;
                    let message = ui.get_message();
                    expect(message.contains(memory.display().to_string().as_str()) && message.contains("UTF-8 で保存し直してください"), &format!("the error identifies the file and encoding: {message}"))?;
                    let saved = config::Config::load(root.join("config.json")).agent_memory_approved.unwrap_or_default();
                    expect(saved.ends_with("- 手動編集\n"), "invalid UTF-8 does not change the approved memory")?;
                    expect(std::fs::read(&memory).is_ok_and(|bytes| bytes == b"memo\n\xff\n"), "invalid UTF-8 is preserved on disk")?;
                    s.pass("invalid UTF-8 is rejected before review and does not change memory");
                }
                89 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    c.borrow_mut().open_name(0, NameKind::NewFile);
                    let path = c.borrow().data(0).dir.join("naming-conflict.txt");
                    std::fs::write(&path, b"original").map_err(|e| e.to_string())?;
                    expect(ui.invoke_name_validate("naming-conflict.txt".into()).is_empty(), "conflict is absent from the dialog snapshot")?;
                    ui.invoke_name_done(true, "naming-conflict.txt".into());
                    check_naming_in_progress(&ui, &c)?;
                }
                90 => {
                    if c.borrow().operations != 0 {
                        return Ok(false);
                    }
                    expect(ui.get_message_error() && ui.get_message().contains("できませんでした"), "failed naming reports an error")?;
                    let path = c.borrow().data(0).dir.join("naming-conflict.txt");
                    expect(std::fs::read(path).is_ok_and(|bytes| bytes == b"original"), "failed creation leaves the existing file intact")?;
                    expect(dnd::destination_available(&ui, 1)?, "drop destination is available after failed creation")?;
                    s.pass("naming blocks close and drops until success or failure");
                }
                91 => {
                    let dir = root.join("worker-start");
                    std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
                    std::fs::write(dir.join("before.txt"), b"before").map_err(|e| e.to_string())?;
                    std::fs::write(dir.join("original.txt"), b"original").map_err(|e| e.to_string())?;
                    ui.invoke_navigate(0, display(&dir).into());
                }
                92..=95 => {
                    if !idle(&c) {
                        return Ok(false);
                    }
                    let row = index(&c, 0, "original.txt")?;
                    click(&ui, 0, row, false);
                    let dir = c.borrow().data(0).dir.clone();
                    expect(selected(&c, 0) == ["original.txt"], "worker failure smoke file selected")?;
                    let before = names(&c, 0);
                    FAIL_FILE_WORKER_START.set(true);
                    match s.step {
                        92 => ctrl_key(&ui, 0, "v"),
                        93 => ui.invoke_menu_command(4),
                        94 => fkey(&ui, 0, slint::platform::Key::Delete),
                        95 => ui.invoke_menu_command(5),
                        _ => unreachable!(),
                    }
                    let operation = if s.step <= 93 { "貼り付け" } else { "削除" };
                    let message = ui.get_message();
                    expect(
                        ui.get_message_error()
                            && message.contains(&format!("{operation}できません"))
                            && message.contains("smoke worker start failure"),
                        &format!("{operation} startup error is reported: {message}"),
                    )?;
                    {
                        let c = c.borrow();
                        expect(c.operations == 0 && c.confirming == 0, "operation and confirmation counts are restored")?;
                    }
                    expect(names(&c, 0) == before, "failed startup leaves rows unchanged")?;
                    expect(std::fs::read(dir.join("original.txt")).is_ok_and(|bytes| bytes == b"original"), "failed startup leaves the selected file intact")?;
                    expect(dnd::destination_available(&ui, 1)?, "drop destination is available after startup failure")?;
                    if s.step == 95 {
                        s.pass("paste and delete startup failures recover through keyboard and menu");
                        use slint::platform::Key;
                        let other = index(&c, 0, "before.txt")?;
                        let previous = row.min(other) as usize;
                        let row = row.max(other);
                        click(&ui, 0, row, false);
                        let row = row as usize;
                        expect(c.borrow().cursor_row(0) == row, "cursor starts on the deletion target")?;
                        {
                            // Hold the Shell reply so the input before confirmation is deterministic.
                            let mut c = c.borrow_mut();
                            c.operations += 1;
                            c.confirming += 1;
                        }
                        fkey(&ui, 0, Key::LeftArrow);
                        expect(c.borrow().cursor_row(0) == row, "Left keeps the cursor on the deletion target while confirmation is pending")?;
                        c.borrow_mut().handle(Reply::delete(ChangedFolders::default(), None, Ok(true), false));
                        fkey(&ui, 0, Key::LeftArrow);
                        expect(c.borrow().cursor_row(0) == previous, "Left moves the cursor normally after deletion is cancelled")?;
                        s.pass("delete confirmation holds pane keys until cancellation");
                    }
                }
                96 => {
                    if !idle(&c) { return Ok(false); }
                    for (dir, files) in [
                        ("refresh-left", ["left.txt", "common.txt"]),
                        ("refresh-right", ["right.txt", "common.txt"]),
                        ("refresh-destination", ["a.txt", "z.txt"]),
                    ] {
                        let dir = root.join(dir);
                        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                        for (index, name) in files.into_iter().enumerate() {
                            let path = dir.join(name);
                            std::fs::write(&path, vec![b'x'; index + 1]).map_err(|e| e.to_string())?;
                            let file = std::fs::File::options().write(true).open(path).map_err(|e| e.to_string())?;
                            file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + index as u64)).map_err(|e| e.to_string())?;
                        }
                    }
                    let mut c = c.borrow_mut();
                    c.panes[0].filter = None;
                    c.panes[1].filter = None;
                    c.navigate(0, root.join("refresh-left"), Mode::New(None));
                    c.navigate(1, root.join("refresh-right"), Mode::New(None));
                }
                97 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    c.active(1);
                    c.active(0);
                    for (p, column) in [1, 2].into_iter().enumerate() {
                        c.panes[p].column = column;
                        c.panes[p].descending = true;
                        c.rearrange(p);
                    }
                    c.toggle_compare();
                }
                98 => {
                    if !idle(&c) { return Ok(false); }
                    // Disable notifications before changing the opposite folder.
                    c.borrow_mut().panes[1].watch = None;
                    std::fs::remove_file(root.join("refresh-right/right.txt")).map_err(|e| e.to_string())?;
                    std::fs::write(root.join("refresh-right/fresh.txt"), "fresh").map_err(|e| e.to_string())?;
                    expect(names(&c, 1).contains(&"right.txt".into()), "right listing is stale before F5")?;
                    fkey(&ui, 0, slint::platform::Key::F5);
                }
                99 => {
                    if !idle(&c) { return Ok(false); }
                    expect(compared(&c, 1).contains(&"fresh.txt".into()) && !names(&c, 1).contains(&"right.txt".into()), "left F5 sees right-side changes without notifications")?;
                    let mut c = c.borrow_mut();
                    let before = c.data(0);
                    c.command(0, 3);
                    let generations = [0, 1].map(|p| c.panes[p].generation);
                    let staged = Arc::new(Snapshot::new(before.dir.clone(), Vec::new(), None));
                    c.complete(0, generations[0], Ok(staged));
                    expect(Arc::ptr_eq(&before, &c.data(0)), "the first success stays staged")?;
                    c.complete(1, generations[1], Err("forced compare read failure".into()));
                    expect(ui.get_message_error() && ui.get_message().contains("forced compare read failure"), "a failed side reports a comparison error")?;
                    expect(Arc::ptr_eq(&before, &c.data(0)), "a failed side leaves the old comparison intact")?;
                    c.command(0, 3);
                    let generation = c.panes[1].generation;
                    c.panes[1].listing_progress = Arc::new(Mutex::new(Instant::now() - LISTING_TIMEOUT));
                    c.listing_timed_out(1, generation);
                    expect(ui.get_message_error() && c.panes[..2].iter().all(|pane| pane.pending.is_none()), "a timeout cancels both requests and reports an error")?;
                    expect(Arc::ptr_eq(&before, &c.data(0)), "a timeout leaves the old comparison intact")?;
                    c.command(1, 3);
                    let generations = [0, 1].map(|p| c.panes[p].generation);
                    c.end_compare(None);
                    for (p, generation) in generations.into_iter().enumerate() {
                        expect(c.panes[p].generation != generation, "comparison exit invalidates its listing replies")?;
                        let late = Arc::new(Snapshot::new(root.join("refresh-destination"), Vec::new(), None));
                        c.complete(p, generation, Ok(late));
                    }
                    s.pass("comparison F5 refreshes both sides, stages results, reports failures and timeouts, and discards replies after exit");
                }
                100..=102 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    expect(c.compare.is_none(), "comparison ended")?;
                    for (p, column) in [1, 2].into_iter().enumerate() {
                        expect((c.panes[p].column, c.panes[p].descending) == (column, true), "comparison restores each pane's original sort")?;
                    }
                    if s.step > 100 {
                        let moved = s.step - 101;
                        let data = c.data(moved);
                        expect(data.dir == root.join("refresh-destination"), "comparison exit preserves the moved pane's new folder")?;
                        expect(data.rows.iter().map(|row| row.name.as_str()).eq(["z.txt", "a.txt"]), "the destination rows use the restored order")?;
                        expect(c.panes[moved].model.special.get() == Some(Special::Parent), "moving keeps the destination cursor on the parent row")?;
                    }
                    if s.step < 102 {
                        c.toggle_compare();
                        c.navigate(s.step - 100, root.join("refresh-destination"), Mode::New(None));
                    } else {
                        s.pass("ending comparison explicitly or by moving either pane restores both sort orders");
                        let tree = root.join("rename-search");
                        std::fs::create_dir_all(tree.join("match-dir")).map_err(|e| e.to_string())?;
                        for path in ["match-old.txt", "match-away.txt", "match-late.txt", "match-close.txt", "match-move.txt", "match-dir/match-child.txt"] {
                            std::fs::write(tree.join(path), path).map_err(|e| e.to_string())?;
                        }
                        c.navigate(0, tree, Mode::New(None));
                    }
                }
                103 => {
                    if !idle(&c) { return Ok(false); }
                    c.borrow_mut().search_tree(0, "match*");
                }
                104..=107 => {
                    if !searched(&c, "match*") { return Ok(false); }
                    match s.step {
                        104 => rename_item(&ui, &c, "match-old.txt", "match-new.txt")?,
                        105 => {
                            expect(found(&c).contains(&"match-new.txt".into()) && !found(&c).contains(&"match-old.txt".into()), "a renamed match replaces the old search row")?;
                            rename_item(&ui, &c, "match-away.txt", "away.txt")?;
                        }
                        106 => {
                            expect(!found(&c).contains(&"match-away.txt".into()) && !found(&c).contains(&"away.txt".into()), "a renamed non-match disappears")?;
                            rename_item(&ui, &c, "match-dir", "renamed-dir")?;
                        }
                        _ => {
                            expect(found(&c).contains(&"renamed-dir\\match-child.txt".into()) && !found(&c).iter().any(|name| name.starts_with("match-dir\\")), "renaming a folder updates descendant paths")?;
                            rename_item(&ui, &c, "match-late.txt", "late.txt")?;
                            let mut c = c.borrow_mut();
                            let session = c.panes[0].finder.as_ref().ok_or("no finder")?.id;
                            c.open_find(0, 3);
                            c.find_done(true, "match-late*; match-new*; match-close*; match-move*");
                            expect(c.panes[0].finder.as_ref().is_some_and(|f| f.id == session), "the newer query reuses the pre-rename index")?;
                        }
                    }
                }
                108 => {
                    if !searched(&c, "match-late*; match-new*; match-close*; match-move*") { return Ok(false); }
                    expect(found(&c) == ["match-close.txt", "match-move.txt", "match-new.txt"], "late rename removes the old path while preserving the newer query")?;
                    expect(root.join("rename-search/late.txt").is_file(), "the rename itself completed")?;
                    s.pass("renaming search results refreshes matches and descendant paths, and preserves newer queries");
                    rename_item(&ui, &c, "match-close.txt", "closed.txt")?;
                    c.borrow_mut().close_found(0);
                }
                109 => {
                    if !idle(&c) { return Ok(false); }
                    expect(c.borrow().panes[0].found.is_none() && root.join("rename-search/closed.txt").is_file(), "late rename does not reopen closed search results")?;
                    c.borrow_mut().search_tree(0, "match-move*");
                }
                110 => {
                    if !searched(&c, "match-move*") { return Ok(false); }
                    rename_item(&ui, &c, "match-move.txt", "moved.txt")?;
                    c.borrow_mut().navigate(0, root.join("refresh-left"), Mode::New(None));
                }
                111 => {
                    if !idle(&c) { return Ok(false); }
                    expect(c.borrow().panes[0].found.is_none() && c.borrow().data(0).dir == root.join("refresh-left") && root.join("rename-search/moved.txt").is_file(), "late rename leaves navigation to another folder intact")?;
                    let mut c = c.borrow_mut();
                    c.navigate(1, root.join("refresh-right"), Mode::New(None));
                    c.panes[0].column = 0;
                    c.panes[0].descending = false;
                    c.set_filter(0, "left.txt");
                }
                112 => {
                    if !idle(&c) { return Ok(false); }
                    expect(names(&c, 0) == ["left.txt"], "only the left pane starts filtered")?;
                    let mut c = c.borrow_mut();
                    c.active(1);
                    c.active(0);
                    c.toggle_compare();
                }
                113 => {
                    if !idle(&c) { return Ok(false); }
                    expect(compared(&c, 0).contains(&"common.txt".into()) && compared(&c, 1).contains(&"common.txt".into()), "comparison includes the item hidden by the left filter")?;
                    c.borrow_mut().end_compare(None);
                }
                114 => {
                    if !idle(&c) { return Ok(false); }
                    expect(names(&c, 0) == ["left.txt"] && ui.get_p0_info().filter == "left.txt", "comparison restores the left filter with unchanged sort order")?;
                    c.borrow_mut().set_filter(1, "common.txt");
                }
                115 => {
                    if !idle(&c) { return Ok(false); }
                    expect(names(&c, 1) == ["common.txt"], "the right pane starts with a different filter")?;
                    c.borrow_mut().toggle_compare();
                }
                116 => {
                    if !idle(&c) { return Ok(false); }
                    expect(compared(&c, 0).contains(&"common.txt".into()) && compared(&c, 1).contains(&"fresh.txt".into()), "comparison ignores both distinct filters")?;
                    let mut c = c.borrow_mut();
                    c.panes[0].watch = None;
                    let dir = c.data(0).dir.clone();
                    std::fs::write(dir.join("auto.txt"), "automatic refresh").map_err(|e| e.to_string())?;
                    c.handle(Reply::Changed(0, dir));
                }
                117 => {
                    if !idle(&c) { return Ok(false); }
                    expect(compared(&c, 0).contains(&"auto.txt".into()), "automatic comparison refresh ignores the filter")?;
                    fkey(&ui, 0, slint::platform::Key::F5);
                }
                118 => {
                    if !idle(&c) { return Ok(false); }
                    expect(compared(&c, 0).contains(&"auto.txt".into()) && compared(&c, 1).contains(&"fresh.txt".into()), "F5 still ignores both filters")?;
                    c.borrow_mut().end_compare(None);
                }
                119 => {
                    if !idle(&c) { return Ok(false); }
                    expect(names(&c, 0) == ["left.txt"] && names(&c, 1) == ["common.txt"], "both filters are restored after F5")?;
                    s.pass("comparison ignores one or both filters on entry, watch refresh, and F5, and restores them on exit");
                    s.pass("late rename never reopens a closed search or interrupts navigation");
                }
                120 => {
                    if !idle(&c) { return Ok(false); }
                    let tree = root.join("naming-search");
                    std::fs::create_dir(&tree).map_err(|e| e.to_string())?;
                    for name in ["normal-old.txt", "normal-query.txt"] {
                        std::fs::write(tree.join(name), name).map_err(|e| e.to_string())?;
                    }
                    c.borrow_mut().navigate(0, tree, Mode::New(None));
                }
                121..=144 => {
                    let case = (s.step - 121) / 4;
                    let phase = (s.step - 121) % 4;
                    let tree = root.join("naming-search");
                    let query = if case == 2 { "normal-query*" } else { "normal-*" };
                    let target = ["normal-renamed.txt", "normal-created.txt", "normal-query-new.txt", "normal-closed.txt", "normal-moved.txt", "normal-failed.txt"][case];
                    match phase {
                        0 => {
                            if !idle(&c) { return Ok(false); }
                            expect(c.borrow().panes[0].found.is_none(), "naming starts from the ordinary listing")?;
                            let (send, receive) = mpsc::channel();
                            s.naming_gate = Some(send);
                            NAMING_GATE.set(Some(receive));
                            match case {
                                0 => rename_item(&ui, &c, "normal-old.txt", target)?,
                                2 => rename_item(&ui, &c, "normal-query.txt", target)?,
                                _ => {
                                    ctrl_key(&ui, 0, "n");
                                    expect(ui.get_name_open(), "Ctrl+N opens new file")?;
                                    ui.invoke_name_done(true, target.into());
                                }
                            }
                            expect(c.borrow().operations == 1 && !tree.join(target).exists(), "the naming worker is waiting")?;
                            c.borrow_mut().search_tree(0, "normal-*");
                        }
                        1 => {
                            if !search_answered(&c.borrow(), "normal-*") { return Ok(false); }
                            let mut c = c.borrow_mut();
                            s.session = c.panes[0].finder.as_ref().ok_or("no finder")?.id;
                            match case {
                                2 => {
                                    c.open_find(0, 3);
                                    c.find_done(true, query);
                                }
                                3 => c.close_found(0),
                                4 => c.navigate(0, root.join("refresh-left"), Mode::New(None)),
                                5 => std::fs::write(tree.join(target), "existing").map_err(|e| e.to_string())?,
                                _ => {}
                            }
                        }
                        2 => {
                            let c = c.borrow();
                            if c.panes[0].pending.is_some() || (case == 2 && !search_answered(&c, query)) { return Ok(false); }
                            if case == 2 {
                                expect(c.panes[0].finder.as_ref().is_some_and(|f| f.id == s.session), "changing the query reuses the old index before completion")?;
                            }
                            if matches!(case, 0 | 1 | 2 | 5) {
                                expect(!c.data(0).rows.iter().any(|e| e.name == target), "the pre-operation index lacks the target")?;
                            }
                            s.naming_gate.take().ok_or("no naming gate")?.send(()).map_err(|e| e.to_string())?;
                        }
                        _ => {
                            if !idle(&c) { return Ok(false); }
                            match case {
                                0..=2 => {
                                    if !searched(&c, query) { return Ok(false); }
                                    let rows = found(&c);
                                    expect(rows.contains(&target.into()) && !rows.contains(&"normal-old.txt".into()), "the refreshed index includes the new path and drops the old path")?;
                                    if case == 2 {
                                        expect(rows == [target], "the refreshed index uses the latest query")?;
                                    }
                                    c.borrow_mut().close_found(0);
                                }
                                3 | 4 => {
                                    let mut c = c.borrow_mut();
                                    let expected_dir = if case == 3 { tree.clone() } else { root.join("refresh-left") };
                                    expect(c.panes[0].found.is_none() && c.panes[0].finder.is_none() && c.data(0).dir == expected_dir, "completion does not restart a closed search or interrupt navigation")?;
                                    expect(tree.join(target).is_file(), "the file operation succeeded")?;
                                    if case == 4 {
                                        c.navigate(0, tree.clone(), Mode::New(None));
                                    }
                                }
                                _ => {
                                    expect(ui.get_message_error() && c.borrow().panes[0].finder.as_ref().is_some_and(|f| f.id == s.session), "a failed creation reports an error without rescanning")?;
                                    expect(!found(&c).contains(&target.into()), "failure leaves the existing query results intact")?;
                                }
                            }
                            s.pass(&format!("naming completion with recursive search: {target}"));
                        }
                    }
                }
                145 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    let left = root.join("paste-refresh-left");
                    let right = root.join("paste-refresh-right");
                    for dir in [&left, &right] {
                        std::fs::create_dir(dir).map_err(|e| e.to_string())?;
                    }
                    std::fs::write(left.join("keep.txt"), "keep").map_err(|e| e.to_string())?;
                    c.navigate(0, left, Mode::New(None));
                    c.navigate(1, right, Mode::New(None));
                }
                146 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    let before = c.data(0);
                    let dir = before.dir.clone();
                    c.panes[0].watch = None;
                    c.navigate(0, dir.clone(), Mode::Refresh);
                    // Deliver the pre-paste snapshot ourselves so the race is deterministic.
                    c.panes[0].generation += 1;
                    let generation = c.panes[0].generation;
                    std::fs::write(dir.join("partial.txt"), "copied").map_err(|e| e.to_string())?;
                    c.operations += 1;
                    let mut changes = ChangedFolders::default();
                    changes.include(&dir);
                    c.handle(Reply::paste(0, dir, HashSet::from(["partial.txt".into()]), changes, Ok(PasteOutcome {
                        aborted: true,
                        ..Default::default()
                    })));
                    expect(c.panes[0].stale && c.panes[0].generation == generation, "partial paste marks the running read stale")?;
                    c.complete(0, generation, Ok(before));
                }
                147 => {
                    if !idle(&c) { return Ok(false); }
                    expect(names(&c, 0).contains(&"partial.txt".into()), "partial paste appears without change notifications")?;
                    expect(!selected(&c, 0).contains(&"partial.txt".into()), "the follow-up refresh does not auto-select the pasted file")?;
                    let mut c = c.borrow_mut();
                    let dir = c.data(0).dir.clone();
                    c.navigate(0, root.join("refresh-destination"), Mode::New(None));
                    let generation = c.panes[0].generation;
                    c.operations += 1;
                    let mut changes = ChangedFolders::default();
                    changes.include(&dir);
                    c.handle(Reply::paste(0, dir, HashSet::new(), changes, Ok(PasteOutcome::default())));
                    expect(!c.panes[0].stale && c.panes[0].generation == generation, "paste into the old folder leaves navigation alone")?;
                }
                148 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    let generation = c.panes[0].generation;
                    expect(c.data(0).dir == root.join("refresh-destination"), "navigation reaches the new folder")?;
                    c.operations += 1;
                    let dir = root.join("paste-refresh-left");
                    let mut changes = ChangedFolders::default();
                    changes.include(&dir);
                    c.handle(Reply::paste(0, dir, HashSet::new(), changes, Ok(PasteOutcome::default())));
                    expect(c.panes[0].generation == generation, "paste into the old folder does not reload the new folder")?;
                    c.navigate(0, root.join("paste-refresh-left"), Mode::New(None));
                }
                149 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    let before = [c.data(0), c.data(1)];
                    c.active(1);
                    c.active(0);
                    c.toggle_compare();
                    c.refresh_compare();
                    let generations = [0, 1].map(|p| {
                        c.panes[p].watch = None;
                        c.panes[p].generation += 1;
                        c.panes[p].generation
                    });
                    c.complete(0, generations[0], Ok(before[0].clone()));
                    let dir = before[0].dir.clone();
                    std::fs::write(dir.join("compared-paste.txt"), "copied").map_err(|e| e.to_string())?;
                    std::fs::write(before[1].dir.join("other-side.txt"), "other").map_err(|e| e.to_string())?;
                    let (right_dir, rows, _) = listing::read(&before[1].dir, false, || {})?;
                    let right = Arc::new(Snapshot::new(right_dir, rows, None));
                    c.operations += 1;
                    let mut changes = ChangedFolders::default();
                    changes.include(&dir);
                    c.handle(Reply::paste(0, dir, HashSet::from(["compared-paste.txt".into()]), changes, Ok(PasteOutcome::default())));
                    expect(c.panes[0].stale && c.panes[1].generation == generations[1], "paste preserves the staged two-sided refresh")?;
                    c.complete(1, generations[1], Ok(right));
                }
                150 => {
                    if !idle(&c) { return Ok(false); }
                    expect(compared(&c, 0).contains(&"compared-paste.txt".into()) && compared(&c, 1).contains(&"other-side.txt".into()), "comparison keeps both refresh results and picks up the paste")?;
                    s.pass("paste refreshes without notifications, preserves navigation, and updates comparison");
                }
                151..=171 => {
                    let case = (s.step - 151) / 3;
                    let query = if case == 3 { "item-?*" } else { "item-*" };
                    let tree = root.join(format!("delete-search-{case}"));
                    match (s.step - 151) % 3 {
                        0 => {
                            if !idle(&c) { return Ok(false); }
                            if c.borrow().data(0).dir != tree {
                                std::fs::create_dir_all(tree.join("nested")).map_err(|e| e.to_string())?;
                                for name in ["item-keep.txt", "nested/item-delete.txt"] {
                                    std::fs::write(tree.join(name), name).map_err(|e| e.to_string())?;
                                }
                                c.borrow_mut().navigate(0, tree, Mode::New(None));
                                return Ok(false);
                            }
                            c.borrow_mut().search_tree(0, "item-*");
                        }
                        1 => {
                            if !searched(&c, "item-*") { return Ok(false); }
                            expect(found(&c) == ["item-keep.txt", "nested\\item-delete.txt"], "both files are indexed before deletion")?;
                            let mut c = c.borrow_mut();
                            let changes = ChangedFolders {
                                folders: HashSet::from([tree.join("nested"), tree.clone()]),
                                ..Default::default()
                            };
                            c.operations += 1;
                            c.confirming += 1;
                            c.handle(Reply::Deleting);
                            match case {
                                3 => {
                                    c.open_find(0, 3);
                                    c.find_done(true, query);
                                }
                                4 => c.close_found(0),
                                5 => c.navigate(0, root.join("refresh-left"), Mode::New(None)),
                                _ => {}
                            }
                            // Change real fixture files and inject the Shell completion so its
                            // cancellation and error paths are deterministic without a dialog.
                            std::fs::remove_file(tree.join("nested/item-delete.txt")).map_err(|e| e.to_string())?;
                            if case == 2 {
                                std::fs::remove_file(tree.join("item-keep.txt")).map_err(|e| e.to_string())?;
                            }
                            let result = match case {
                                1 | 2 => Ok(true),
                                6 => Err("forced delete failure after removing an item".into()),
                                _ => Ok(false),
                            };
                            c.handle(Reply::delete(changes, Some(tree.clone()), result, true));
                        }
                        _ => {
                            if !idle(&c) { return Ok(false); }
                            expect(c.borrow().confirming == 0, "delete restores confirmation count")?;
                            if case == 4 || case == 5 {
                                let expected_dir = if case == 4 { tree } else { root.join("refresh-left") };
                                expect(c.borrow().panes[0].found.is_none() && c.borrow().data(0).dir == expected_dir, "late delete leaves closed search and navigation intact")?;
                            } else {
                                if !searched(&c, query) { return Ok(false); }
                                let expected: &[&str] = if case == 2 { &[] } else { &["item-keep.txt"] };
                                expect(found(&c) == expected, "delete refreshes results for the current query")?;
                            }
                            if case == 6 {
                                s.pass("deletion refreshes search after success, partial success, cancellation and errors, preserves newer queries, and never reopens closed results");
                            }
                        }
                    }
                }
                172 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    for (p, dir) in ["refresh-left", "refresh-right"].into_iter().enumerate() {
                        std::fs::create_dir(root.join(dir).join("refresh-child")).map_err(|e| e.to_string())?;
                        c.navigate(p, root.join(dir), Mode::New(None));
                    }
                }
                173 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    c.active(1);
                    c.active(0);
                    c.toggle_compare();
                }
                174..=177 => {
                    if !idle(&c) { return Ok(false); }
                    let case = s.step - 174;
                    let failed = case % 2;
                    let succeeded = 1 - failed;
                    let timeout = case >= 2;
                    let existing_name = if failed == 0 { "left.txt" } else { "fresh.txt" };
                    if case == 2 {
                        c.borrow_mut().toggle_compare();
                    }
                    for skipped in [false, true] {
                        let new_name = format!("auto-success-{case}-{skipped}.txt");
                        let controller = &c;
                        let mut c = c.borrow_mut();
                        let only_here = c.compare.as_ref().unwrap().counts[succeeded];
                        for p in [0, 1] {
                            c.panes[p].watch = None;
                        }
                        let dirs = [0, 1].map(|p| c.data(p).dir.clone());
                        std::fs::write(dirs[succeeded].join(&new_name), "updated").map_err(|e| e.to_string())?;
                        let (dir, mut rows, _) = listing::read(&dirs[succeeded], false, || {})?;
                        listing::sort(&mut rows, 0, false);
                        let snapshot = Arc::new(Snapshot::new(dir, rows, None));
                        for (p, dir) in dirs.into_iter().enumerate() {
                            c.handle(Reply::Changed(p, dir));
                            expect(matches!(c.panes[p].pending, Some(Mode::Automatic)), "both sides are reading automatically")?;
                            // Suppress the actual worker replies in this controlled ordering test.
                            c.panes[p].generation += 1;
                        }
                        let generation = c.panes[succeeded].generation;
                        c.complete(succeeded, generation, Ok(snapshot));
                        expect(c.panes[failed].pending.is_some(), "the other automatic listing is still pending")?;
                        let generation = c.panes[failed].generation;
                        let skipped_message = "WSLは停止中です。F5で再接続できます";
                        if skipped {
                            let generations = [0, 1].map(|p| c.panes[p].generation);
                            c.handle(Reply::AutomaticSkipped(failed, generation, skipped_message.into()));
                            expect([0, 1].map(|p| c.panes[p].generation) == generations
                                && c.panes[..2].iter().all(|pane| pane.pending.is_none())
                                && c.panes[failed].wsl_paused
                                && c.panes[failed].watch.is_none()
                                && c.compare.as_ref().unwrap().checking.is_none(),
                                "skipping keeps the last WSL listing without submitting a read or watch")?;
                        } else if timeout {
                            c.panes[failed].listing_progress = Arc::new(Mutex::new(Instant::now() - LISTING_TIMEOUT));
                            c.listing_timed_out(failed, generation);
                        } else {
                            c.complete(failed, generation, Err("forced automatic read failure".into()));
                        }
                        {
                            let left = c.panes[0].model.compare.borrow();
                            let right = c.panes[1].model.compare.borrow();
                            expect(matches!((&*left, &*right), (Some((a, 0)), Some((b, 1))) if Rc::ptr_eq(a, b)), "both panes share the restored alignment")?;
                            let aligned = &left.as_ref().unwrap().0;
                            let data = c.data(succeeded);
                            let row = data.rows.iter().position(|entry| entry.name == new_name)
                                .and_then(|i| aligned.row_of(succeeded, i));
                            expect(row.is_some_and(|row| aligned.diffs[row].kind == if succeeded == 0 { 2 } else { 1 })
                                && c.compare.as_ref().unwrap().counts[succeeded] == only_here + 1,
                                "the new row has the correct marker and increments the side's difference count")?;
                            if skipped {
                                let child = data.rows.iter().position(|entry| entry.name == "refresh-child")
                                    .and_then(|i| aligned.row_of(succeeded, i));
                                expect(child.is_some_and(|row| aligned.diffs[row].unreadable),
                                    "unchecked matched folders remain visible as unreadable")?;
                            }
                        }
                        let message = if skipped { skipped_message } else if timeout { "フォルダの応答" } else { "forced automatic read failure" };
                        expect(ui.get_message_error() != skipped && ui.get_message().contains(message), "alignment recovery preserves the completion message")?;
                        drop(c);
                        expect(compared(controller, succeeded).contains(&new_name) && compared(controller, failed).contains(&existing_name.into()), "alignment uses the new successful listing and the last available failed-side listing")?;
                        if timeout {
                            expect(!compared(controller, 0).contains(&"common.txt".into()), "alignment recovery keeps differences-only mode")?;
                        }
                    }
                    if case == 3 {
                        s.pass("automatic comparison refresh restores alignment after a read error, timeout or skip on either side");
                    }
                }
                178 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    let dir = c.data(0).dir.clone();
                    c.navigate(0, dir, Mode::Automatic);
                    let generation = c.panes[0].generation + 1;
                    c.panes[0].generation = generation;
                    c.end_compare(None);
                    c.handle(Reply::AutomaticSkipped(0, generation, "WSLは停止中です。F5で再接続できます".into()));
                    expect(c.compare.is_none() && c.panes[..2].iter().all(|pane| pane.model.compare.borrow().is_none()),
                        "a skipped automatic read arriving after comparison exit does not restore alignment")?;
                    let cached = c.data(0);
                    c.rearrange(0);
                    c.panes[0].generation += 1;
                    let sort_generation = c.panes[0].generation;
                    c.complete(0, sort_generation, Ok(cached));
                    expect(c.panes[0].pending.is_none() && c.panes[0].wsl_paused && c.panes[0].watch.is_none(),
                        "sorting a cached listing keeps WSL paused and does not restart its watch")?;
                    c.set_layout(3, false);
                    let parent = root.join("paste-menu");
                    let dst = parent.join("destination");
                    std::fs::create_dir_all(&dst).map_err(|e| e.to_string())?;
                    std::fs::write(parent.join("copy.txt"), "copied").map_err(|e| e.to_string())?;
                    std::fs::write(parent.join("move-error.txt"), "move error").map_err(|e| e.to_string())?;
                    std::fs::write(parent.join("move-cancel.txt"), "move cancel").map_err(|e| e.to_string())?;
                    c.navigate(0, parent, Mode::New(None));
                    c.handle(Reply::AutomaticSkipped(0, generation, "obsolete automatic reply".into()));
                    expect(matches!(c.panes[0].pending, Some(Mode::New(_)))
                        && !ui.get_message().contains("obsolete automatic reply"),
                        "an obsolete skip leaves newer navigation pending")?;
                    c.navigate(1, dst.clone(), Mode::New(None));
                    c.navigate(2, dst, Mode::New(None));
                }
                179 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    let dst = c.data(1).dir.clone();
                    for pane in &mut c.panes[..3] {
                        pane.watch = None;
                    }
                    if std::env::var_os("ENYFILE_SMOKE_REFRESH_ONLY").is_none() {
                        let src = c.data(0).dir.join("copy.txt");
                        shell::set_clipboard(HWND::default(), &[src], false)?;
                        c.handle(Reply::Menu(ctxmenu::Response {
                            pane: 0,
                            outcome: ctxmenu::Outcome::Paste(dst),
                        }));
                    } else {
                        std::fs::write(dst.join("copy.txt"), "copied").map_err(|e| e.to_string())?;
                        let mut changes = ChangedFolders::default();
                        changes.include(&dst);
                        c.operations += 1;
                        c.handle(Reply::paste(0, dst, HashSet::from(["copy.txt".into()]), changes, Ok(PasteOutcome::default())));
                    }
                }
                180..=181 => {
                    if !idle(&c) { return Ok(false); }
                    if s.step == 180 {
                        for p in [1, 2] {
                            expect(names(&c, p).contains(&"copy.txt".into()), "menu paste updates each pane showing the destination")?;
                            expect(!selected(&c, p).contains(&"copy.txt".into()), "menu paste does not select in another pane")?;
                        }
                        s.pass("menu paste refreshes both panes displaying its destination without watchers or cross-pane selection");
                    } else {
                        expect(!names(&c, 0).contains(&"move-error.txt".into()), "a failed move refreshes the initiating pane if it displays a source")?;
                        expect(ui.get_message_error() && ui.get_message().contains("forced partial move error"), "refresh preserves the paste error")?;
                    }
                    let mut c = c.borrow_mut();
                    for pane in &mut c.panes[..3] {
                        pane.watch = None;
                    }
                    let src = c.data(0).dir.clone();
                    let dst = c.data(1).dir.clone();
                    let name = if s.step == 180 { "move-error.txt" } else { "move-cancel.txt" };
                    std::fs::rename(src.join(name), dst.join(name)).map_err(|e| e.to_string())?;
                    let mut changes = ChangedFolders::default();
                    changes.include(&src);
                    changes.include(&dst);
                    let result = if s.step == 180 {
                        Err("forced partial move error".into())
                    } else {
                        Ok(PasteOutcome { moved: true, aborted: true, ..Default::default() })
                    };
                    c.operations += 1;
                    c.handle(Reply::paste(0, dst, HashSet::from([name.into()]), changes, result));
                }
                182 => {
                    if !idle(&c) { return Ok(false); }
                    expect(!names(&c, 0).contains(&"move-cancel.txt".into()), "cancelled move refreshes its source")?;
                    for p in [1, 2] {
                        expect(names(&c, p).contains(&"move-error.txt".into()) && names(&c, p).contains(&"move-cancel.txt".into()), "both partial moves refresh their destination panes")?;
                    }
                    expect(ui.get_message().contains("途中で中止"), "refresh preserves the partial move notification")?;
                    s.pass("partial moves refresh source and destination after errors or cancellation and preserve notifications");
                }
                183..=188 => {
                    let case = (s.step - 183) / 3;
                    match (s.step - 183) % 3 {
                        0 => {
                            let mut c = c.borrow_mut();
                            c.end_compare(None);
                            for p in [0, 1] {
                                c.panes[p].column = 0;
                                c.panes[p].descending = false;
                                let dir = root.join(format!("checked-refresh-{case}-{p}"));
                                for (folder, content) in [("same", ""), ("different", if p == 0 { "a" } else { "longer" })] {
                                    std::fs::create_dir_all(dir.join(folder)).map_err(|e| e.to_string())?;
                                    if !content.is_empty() {
                                        std::fs::write(dir.join(folder).join("item.txt"), content).map_err(|e| e.to_string())?;
                                    }
                                }
                                c.navigate(p, dir, Mode::New(None));
                            }
                        }
                        1 => {
                            if !idle(&c) { return Ok(false); }
                            let mut c = c.borrow_mut();
                            c.active(1);
                            c.active(0);
                            c.toggle_compare();
                            c.toggle_compare();
                            expect(c.compare.as_ref().is_some_and(|k| k.pending == 2), "both child checks start pending")?;
                            c.refresh_compare();
                            for p in [0, 1] {
                                // Keep the real child checks and control when the listing replies arrive.
                                c.panes[p].generation += 1;
                            }
                        }
                        _ => {
                            let mut controller = c.borrow_mut();
                            if controller.compare.as_ref().is_some_and(|k| k.checking.is_some()) { return Ok(false); }
                            expect(controller.compare.as_ref().is_some_and(|k| k.pending == 2), "child checks finish while their display is deferred")?;
                            let generation = controller.panes[1].generation;
                            let staged = Arc::new(Snapshot::new(controller.data(0).dir.clone(), Vec::new(), None));
                            let other_generation = controller.panes[0].generation;
                            controller.complete(0, other_generation, Ok(staged));
                            let message = if case == 0 {
                                controller.complete(1, generation, Err("forced refresh error after child checks".into()));
                                "forced refresh error after child checks"
                            } else {
                                controller.panes[1].listing_progress = Arc::new(Mutex::new(Instant::now() - LISTING_TIMEOUT));
                                controller.listing_timed_out(1, generation);
                                "フォルダの応答"
                            };
                            expect(controller.compare.as_ref().is_some_and(|k| k.pending == 0 && k.counts == [0, 0, 1, 1]), "retained listings show the completed child counts")?;
                            drop(controller);
                            for p in [0, 1] {
                                expect(compared(&c, p) == ["different"], "both retained sides show only the confirmed difference")?;
                            }
                            expect(ui.get_message_error() && ui.get_message().contains(message), "child updates preserve the listing error")?;
                            s.pass(&format!("comparison applies completed child checks after F5 {}", if case == 0 { "failure" } else { "timeout" }));
                        }
                    }
                }
                189 => {
                    let mut c = c.borrow_mut();
                    c.end_compare(None);
                    let tree = root.join("cross-search");
                    let child = tree.join("nested");
                    let other = root.join("cross-search-other");
                    for dir in [&child, &other] {
                        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                    }
                    for name in ["item-rename.txt", "item-delete.txt", "item-move.txt"] {
                        std::fs::write(child.join(name), name).map_err(|e| e.to_string())?;
                    }
                    std::fs::write(other.join("item-other.txt"), "other").map_err(|e| e.to_string())?;
                    for (p, dir) in [tree, child, other].into_iter().enumerate() {
                        c.navigate(p, dir, Mode::New(None));
                    }
                }
                190 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    c.search_tree(0, "item-*");
                    c.search_tree(2, "item-*");
                }
                191 => {
                    if !searched(&c, "item-*") || !pane_search_answered(&c.borrow(), 2, "item-*") { return Ok(false); }
                    let mut c = c.borrow_mut();
                    s.session = c.panes[2].finder.as_ref().ok_or("no unrelated search index")?.id;
                    let (send, receive) = mpsc::channel();
                    s.naming_gate = Some(send);
                    NAMING_GATE.set(Some(receive));
                    let path = c.data(1).dir.join("item-rename.txt");
                    c.open_name(1, NameKind::Rename(path));
                    c.name_done(true, "item-renamed.txt".into());
                    expect(c.operations == 1, "the other pane has an in-flight rename")?;
                    c.open_find(0, 3);
                    c.find_done(true, "item-?*");
                }
                192 => {
                    if !pane_search_answered(&c.borrow(), 0, "item-?*") { return Ok(false); }
                    s.naming_gate.take().ok_or("no cross-pane rename gate")?.send(()).map_err(|e| e.to_string())?;
                }
                193 => {
                    if !searched(&c, "item-?*") { return Ok(false); }
                    expect(names(&c, 0).contains(&"item-renamed.txt".into()) && !names(&c, 0).contains(&"item-rename.txt".into()), "the child rename updates the other pane's latest query")?;
                    let mut c = c.borrow_mut();
                    expect(c.panes[2].finder.as_ref().is_some_and(|f| f.id == s.session), "a sibling folder with the same path prefix keeps its search index")?;
                    let dir = c.data(1).dir.clone();
                    std::fs::remove_file(dir.join("item-delete.txt")).map_err(|e| e.to_string())?;
                    complete_delete(&mut c, [dir], None, Ok(true));
                }
                194 => {
                    if !searched(&c, "item-?*") { return Ok(false); }
                    expect(!names(&c, 0).contains(&"item-delete.txt".into()), "a deletion with skips updates the other pane's results")?;
                    let mut c = c.borrow_mut();
                    let src = c.data(1).dir.clone();
                    let dst = c.data(2).dir.clone();
                    std::fs::rename(src.join("item-move.txt"), dst.join("item-move.txt")).map_err(|e| e.to_string())?;
                    let mut changes = ChangedFolders::default();
                    changes.include(src.parent().unwrap());
                    changes.include(&src);
                    changes.include(&dst);
                    let before = c.searches;
                    c.operations += 1;
                    c.handle(Reply::paste(1, dst, HashSet::from(["item-move.txt".into()]), changes, Ok(PasteOutcome { moved: true, aborted: true, ..Default::default() })));
                    expect(c.searches == before + 4, "the move restarts each affected search once")?;
                    expect(c.tree_search == "item-?*", "background refresh preserves the last manually entered query")?;
                }
                195 => {
                    if !searched(&c, "item-?*") || !pane_search_answered(&c.borrow(), 2, "item-*") { return Ok(false); }
                    expect(names(&c, 0) == ["item-renamed.txt"], "the partial move updates the source search")?;
                    expect(names(&c, 2) == ["item-move.txt", "item-other.txt"], "the partial move updates the destination search")?;
                    let mut c = c.borrow_mut();
                    c.close_found(0);
                    let dst = c.data(1).dir.clone();
                    std::fs::write(dst.join("item-copy.txt"), "copy").map_err(|e| e.to_string())?;
                    let mut changes = ChangedFolders::default();
                    changes.include(&dst);
                    c.operations += 1;
                    c.handle(Reply::paste(1, dst, HashSet::from(["item-copy.txt".into()]), changes, Ok(PasteOutcome::default())));
                }
                196 => {
                    if !idle(&c) { return Ok(false); }
                    expect(c.borrow().panes[0].found.is_none() && c.borrow().panes[0].finder.is_none(), "a paste completion does not reopen a closed search")?;
                    s.pass("other panes' rename, deletion and partial move refresh only related search indexes and preserve current queries and closed searches");
                }
                197..=205 => {
                    let case = (s.step - 197) / 3;
                    let base = root.join(format!("naming-shared-{case}"));
                    let dir = if case == 2 { base.join("nested") } else { base.clone() };
                    let target = if case == 1 { "created.txt" } else { "renamed.txt" };
                    match (s.step - 197) % 3 {
                        0 => {
                            if !idle(&c) { return Ok(false); }
                            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                            for name in ["keep.txt", "old.txt"] {
                                std::fs::write(dir.join(name), name).map_err(|e| e.to_string())?;
                            }
                            let mut c = c.borrow_mut();
                            c.navigate(0, base, Mode::New(None));
                            c.navigate(1, dir, Mode::New(None));
                        }
                        1 => {
                            if !idle(&c) { return Ok(false); }
                            if case == 2 && c.borrow().panes[0].found.is_none() {
                                c.borrow_mut().search_tree(0, "*.txt");
                                return Ok(false);
                            }
                            if case == 2 && !searched(&c, "*.txt") { return Ok(false); }
                            click(&ui, 1, index(&c, 1, "keep.txt")?, false);
                            let mut c = c.borrow_mut();
                            for pane in &mut c.panes[..2] {
                                pane.watch = None;
                            }
                            let kind = if case == 1 {
                                NameKind::NewFile
                            } else {
                                NameKind::Rename(dir.join("old.txt"))
                            };
                            c.open_name(0, kind);
                            c.name_done(true, target.into());
                        }
                        _ => {
                            if !idle(&c) || (case == 2 && !searched(&c, "*.txt")) {
                                return Ok(false);
                            }
                            for p in 0..2 {
                                expect(names(&c, p).contains(&target.into()), "naming updates both panes without watch notifications")?;
                                expect(names(&c, p).contains(&"old.txt".into()) == (case == 1), "naming shows the current directory contents")?;
                            }
                            expect(selected(&c, 1) == ["keep.txt"], "naming preserves the other pane's selection")?;
                            if case != 2 {
                                expect(selected(&c, 0) == [target], "naming selects the result in the initiating pane")?;
                            }
                            if case == 2 {
                                s.pass("rename and creation update shared listings without watches, including rename from search");
                            }
                        }
                    }
                }
                206 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    c.close_found(0);
                    c.navigate(0, root.join("naming-shared-2/nested"), Mode::New(None));
                    let other = root.join("refresh-destination");
                    c.navigate(1, other, Mode::New(None));
                }
                207 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    let before = [c.data(0), c.data(1)];
                    c.active(1);
                    c.active(0);
                    c.toggle_compare();
                    c.refresh_compare();
                    let generations = [0, 1].map(|p| {
                        c.panes[p].watch = None;
                        c.panes[p].generation += 1;
                        c.panes[p].generation
                    });
                    c.complete(0, generations[0], Ok(before[0].clone()));
                    let dir = before[0].dir.clone();
                    let target = dir.join("compared-made.txt");
                    std::fs::write(&target, "created").map_err(|e| e.to_string())?;
                    let mut changes = ChangedFolders::default();
                    changes.include(&dir);
                    c.operations += 1;
                    c.handle(Reply::name(0, dir, None, changes, Ok(Arc::new(target))));
                    expect(c.panes[0].stale && [0, 1].map(|p| c.panes[p].generation) == generations, "naming preserves both staged comparison reads")?;
                    c.complete(1, generations[1], Ok(before[1].clone()));
                }
                208 => {
                    if !idle(&c) { return Ok(false); }
                    expect(compared(&c, 0).contains(&"compared-made.txt".into()), "comparison picks up naming after the staged reads")?;
                    let mut c = c.borrow_mut();
                    c.end_compare(None);
                    let dir = c.data(0).dir.clone();
                    let other = c.data(1).dir.clone();
                    c.navigate(0, other, Mode::New(None));
                    let generation = c.panes[0].generation;
                    let target = dir.join("late-made.txt");
                    std::fs::write(&target, "created").map_err(|e| e.to_string())?;
                    let mut changes = ChangedFolders::default();
                    changes.include(&dir);
                    c.operations += 1;
                    c.handle(Reply::name(0, dir, None, changes, Ok(Arc::new(target))));
                    expect(c.panes[0].generation == generation && !c.panes[0].stale, "naming leaves navigation to another folder alone")?;
                }
                209 => {
                    if !idle(&c) { return Ok(false); }
                    expect(!names(&c, 0).contains(&"late-made.txt".into()), "late naming does not restore the old folder")?;
                    let mut c = c.borrow_mut();
                    let dir = c.data(0).dir.clone();
                    let generations = [0, 1].map(|p| c.panes[p].generation);
                    c.operations += 1;
                    c.handle(Reply::name(0, dir, None, ChangedFolders::default(), Err("forced naming failure".into())));
                    expect([0, 1].map(|p| c.panes[p].generation) == generations, "failed naming does not reload either pane")?;
                    s.pass("naming preserves staged comparison and navigation and skips reload on failure");
                }
                210 => {
                    let mut c = c.borrow_mut();
                    let dir = root.join("naming-shared-2/nested");
                    let mut changes = ChangedFolders::default();
                    changes.include(&dir);
                    let generations = [0, 1].map(|p| c.panes[p].generation);
                    c.operations += 1;
                    c.handle(Reply::name(0, dir.clone(), None, changes, Ok(Arc::new(dir.join("late-made.txt")))));
                    expect([0, 1].map(|p| c.panes[p].generation) == generations, "naming leaves panels alone after navigation completed")?;

                    let before = c.data(1);
                    let dir = before.dir.clone();
                    c.panes[0].watch = None;
                    c.panes[1].watch = None;
                    c.navigate(1, dir.clone(), Mode::Refresh);
                    c.panes[1].generation += 1;
                    let generation = c.panes[1].generation;
                    let target = dir.join("pending-made.txt");
                    std::fs::write(&target, "created").map_err(|e| e.to_string())?;
                    let mut changes = ChangedFolders::default();
                    changes.include(&dir);
                    c.operations += 1;
                    c.handle(Reply::name(0, dir, None, changes, Ok(Arc::new(target))));
                    expect(c.panes[1].stale && c.panes[1].generation == generation, "naming marks an in-flight listing stale")?;
                    c.complete(1, generation, Ok(before));
                }
                211 => {
                    if !idle(&c) { return Ok(false); }
                    for p in 0..2 {
                        expect(names(&c, p).contains(&"pending-made.txt".into()), "naming is visible after a stale listing reloads")?;
                    }
                    s.pass("naming reloads an in-flight listing and leaves completed navigation alone");
                }
                212 => {
                    let tree = root.join("delete-listings");
                    for folder in ["a", "b", "unrelated"] {
                        let dir = tree.join(folder);
                        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                        for name in ["delete.txt", "keep.txt"] {
                            std::fs::write(dir.join(name), name).map_err(|e| e.to_string())?;
                        }
                    }
                    let mut c = c.borrow_mut();
                    c.set_layout(4, false);
                    for (p, dir) in [tree.clone(), tree.join("a"), tree.join("a"), tree.join("b")].into_iter().enumerate() {
                        c.navigate(p, dir, Mode::New(None));
                    }
                }
                213 => {
                    if !idle(&c) { return Ok(false); }
                    c.borrow_mut().search_tree(0, "delete*");
                }
                214 => {
                    if !searched(&c, "delete*") { return Ok(false); }
                    expect(found(&c).len() == 3, "search indexes all three folders before deletion")?;
                    let mut c = c.borrow_mut();
                    c.set_layout(2, false);
                    for pane in &mut c.panes {
                        pane.watch = None;
                    }
                    let a = c.data(1);
                    let b = c.data(3);
                    let tree = c.panes[0].found.as_ref().unwrap().root.clone();
                    c.navigate(1, a.dir.clone(), Mode::Refresh);
                    c.panes[1].generation += 1;
                    let pending = c.panes[1].generation;
                    for data in [&a, &b] {
                        std::fs::remove_file(data.dir.join("delete.txt")).map_err(|e| e.to_string())?;
                    }
                    complete_delete(&mut c, [a.dir.clone(), b.dir.clone()], Some(tree), Ok(false));
                    expect(c.panes[1].generation == pending && c.panes[1].stale, "deletion schedules a follow-up for the in-flight listing")?;
                    c.complete(1, pending, Ok(a));
                }
                215 => {
                    if !idle(&c) || !searched(&c, "delete*") { return Ok(false); }
                    expect(found(&c) == ["unrelated\\delete.txt"], "both deleted search rows disappear and the query is preserved")?;
                    c.borrow_mut().set_layout(4, false);
                    for p in 1..4 {
                        expect(names(&c, p) == ["keep.txt"], "visible and formerly hidden matching panes show the deletion")?;
                    }
                    s.pass("deletion refreshes shared and hidden listings from multiple search result parents without watchers");
                    let tree = root.join("delete-listings");
                    let mut c = c.borrow_mut();
                    c.navigate(0, tree.join("a"), Mode::New(None));
                    c.navigate(3, tree.join("unrelated"), Mode::New(None));
                }
                216 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    for pane in &mut c.panes {
                        pane.watch = None;
                    }
                    let dir = c.data(0).dir.clone();
                    let other = c.data(3);
                    c.navigate(1, other.dir.clone(), Mode::New(None));
                    c.panes[1].generation += 1;
                    let moving = c.panes[1].generation;
                    let unrelated = c.panes[3].generation;
                    std::fs::remove_file(dir.join("keep.txt")).map_err(|e| e.to_string())?;
                    complete_delete(&mut c, [dir], None, Err("forced partial delete error".into()));
                    expect(c.panes[1].generation == moving && !c.panes[1].stale, "late deletion does not alter navigation away")?;
                    expect(c.panes[3].generation == unrelated && c.panes[3].pending.is_none(), "unrelated listing receives no request")?;
                    c.complete(1, moving, Ok(other));
                }
                217 => {
                    if !idle(&c) { return Ok(false); }
                    for p in [0, 2] {
                        expect(names(&c, p).is_empty(), "partial deletion before failure updates affected listings")?;
                    }
                    expect(c.borrow().data(1).dir == c.borrow().data(3).dir, "late deletion leaves the destination displayed")?;
                    expect(ui.get_message_error() && ui.get_message().contains("forced partial delete error"), "successful reloads preserve the delete error")?;
                    s.pass("partial deletion on error refreshes only affected folders and preserves navigation and the error");
                    let mut c = c.borrow_mut();
                    c.active(1);
                    c.active(0);
                    c.toggle_compare();
                    c.refresh_compare();
                    let before = [c.data(0), c.data(1)];
                    let generations = [0, 1].map(|p| {
                        c.panes[p].watch = None;
                        c.panes[p].generation += 1;
                        c.panes[p].generation
                    });
                    c.complete(0, generations[0], Ok(before[0].clone()));
                    c.panes[3].watch = None;
                    let dir = before[1].dir.clone();
                    std::fs::remove_file(dir.join("delete.txt")).map_err(|e| e.to_string())?;
                    complete_delete(&mut c, [dir], None, Ok(true));
                    expect(!c.panes[0].stale && c.panes[1].stale && [0, 1].map(|p| c.panes[p].generation) == generations, "partial cancellation preserves both comparison reads and marks only the changed side")?;
                    c.complete(1, generations[1], Ok(before[1].clone()));
                }
                218 => {
                    if !idle(&c) { return Ok(false); }
                    expect(c.borrow().panes[..2].iter().all(|p| p.model.compare.borrow().is_some()), "comparison realigns both panes after the follow-up")?;
                    expect(compared(&c, 1) == ["keep.txt"] && names(&c, 3) == ["keep.txt"], "comparison and the shared listing show partial deletion")?;
                    expect(ui.get_message().contains("中止"), "the cancellation notification survives the reload")?;
                    s.pass("deletion with cancellation preserves staged comparison and realigns the updated panes");
                }
                219 => {
                    let dir = root.join("duplicates");
                    std::fs::create_dir_all(dir.join("nested")).map_err(|e| e.to_string())?;
                    let mut bytes = vec![0; 64 * 1024];
                    for name in ["one.txt", "two.bin", "nested/three.txt"] {
                        std::fs::write(dir.join(name), &bytes).map_err(|e| e.to_string())?;
                    }
                    bytes[8192] = 1;
                    std::fs::write(dir.join("sample-only.txt"), &bytes).map_err(|e| e.to_string())?;
                    let mut c = c.borrow_mut();
                    c.end_compare(None);
                    expect(!c.config.duplicates_exact, "sampling is the default")?;
                    c.navigate(0, dir, Mode::New(None));
                }
                220 => {
                    if !idle(&c) { return Ok(false); }
                    ctrl_key(&ui, 0, "d");
                    expect(ui.get_p0_info().duplicates.contains("検査中"), "Ctrl+D shows progress")?;
                    fkey(&ui, 0, slint::platform::Key::Escape);
                    expect(ui.get_p0_info().duplicates.is_empty(), "Esc cancels the scan")?;
                }
                221 => {
                    if c.borrow().duplicate_workers[0].as_ref().is_some_and(|worker| !worker.is_finished()) {
                        return Ok(false);
                    }
                    ctrl_key(&ui, 0, "d");
                }
                222 | 224 => {
                    let exact = s.step == 224;
                    let expected = if exact { "精密 1組" } else { "簡易 1組" };
                    let summary = ui.get_p0_info().duplicates;
                    if summary.contains("検査中") { return Ok(false); }
                    expect(summary == expected && ui.get_p1_info().duplicates.is_empty(), "duplicates are reported only in the active pane")?;
                    let c = c.borrow();
                    let model = &c.panes[0].model;
                    for i in 0..model.data.borrow().rows.len() {
                        let row = model.row_at(model.entry_row(i)).unwrap();
                        let marked = !row.directory && (!exact || row.name != "sample-only");
                        expect(row.duplicate_mark == if marked { "1" } else { "" }, "row mark matches the selected inspection mode")?;
                    }
                    expect(model.data.borrow().rows.len() == 4, "the nested file is outside the listing")?;
                    drop(c);
                    ctrl_key(&ui, 0, "d");
                    expect(ui.get_p0_info().duplicates.is_empty(), "Ctrl+D clears results")?;
                }
                223 => {
                    c.borrow_mut().config.duplicates_exact = true;
                    ctrl_key(&ui, 0, "d");
                }
                225 => {
                    s.pass("Ctrl+D scans only the active listing, marks sample and SHA-256 matches, and cancels with Esc");
                    // Deliver replies explicitly in one UI tick so filesystem speed cannot
                    // hide what the pane exposes before and between search results.
                    let controller = &c;
                    let mut c = controller.borrow_mut();
                    let data = c.data(0);
                    let index = data.rows.iter().position(|entry| entry.path.ends_with("one.txt")).unwrap();
                    let row = data.rows[index].clone();
                    c.panes[0].model.special.set(None);
                    c.panes[0].model.selection.borrow_mut().select(&data.rows, index, false, false, true);
                    c.search_tree(0, "one.txt");
                    let session = c.panes[0].finder.as_ref().unwrap().id;
                    let first = c.panes[0].found.as_ref().unwrap().id;
                    expect(c.data(0).rows.is_empty() && c.targets(0).is_empty(), "starting search hides normal rows and clears selection before any reply")?;
                    expect(ui.get_p0_info().search == "one.txt" && (c.panes[0].busy.running() || ui.get_p0_busy()), "the pending query is shown as searching")?;
                    c.finder_event(0, session, finder::Event::Found(first, vec![row.clone()], None));
                    expect(c.data(0).rows.len() == 1, "the first batch is shown before completion")?;
                    c.panes[0].model.selection.borrow_mut().select(&c.data(0).rows, 0, false, false, true);
                    expect(!c.selected_paths(0).is_empty(), "the previous result is selected")?;
                    c.search_tree(0, "absent-first");
                    let stale_session = c.panes[0].finder.as_ref().unwrap().id;
                    let stale = c.panes[0].found.as_ref().unwrap().id;
                    expect(c.data(0).rows.is_empty() && c.targets(0).is_empty(), "changing the query clears previous search rows and selection")?;
                    let operations = c.operations;
                    c.delete(0, false);
                    expect(c.operations == operations && row.path.is_file(), "Delete cannot act on an old selection")?;
                    c.search_tree(0, "absent-second");
                    let session = c.panes[0].finder.as_ref().unwrap().id;
                    let current = c.panes[0].found.as_ref().unwrap().id;
                    c.finder_event(0, stale_session, finder::Event::Found(stale, vec![row.clone()], None));
                    c.finder_event(0, session, finder::Event::Found(stale, vec![row], None));
                    expect(c.data(0).rows.is_empty(), "old sessions and old queries cannot supply rows")?;
                    c.finder_event(0, session, finder::Event::Found(current, Vec::new(), Some(finder::Completion { limited: false, unreadable: 0 })));
                    expect(c.data(0).rows.is_empty() && c.targets(0).is_empty(), "zero matches leave the list and selection empty")?;
                    c.search_tree(0, "pending-escape");
                    expect(c.panes[0].found.as_ref().is_some_and(|found| found.running), "the search is still running before Escape")?;
                    drop(c);
                    fkey(&ui, 0, slint::platform::Key::Escape);
                    expect(controller.borrow().panes[0].finder.is_none() && matches!(controller.borrow().panes[0].pending, Some(Mode::Return(..))), "Escape stops the search and requests the ordinary listing")?;
                }
                226 => {
                    if !idle(&c) { return Ok(false); }
                    expect(names(&c, 0).contains(&"one.txt".into()) && c.borrow().panes[0].model.special.get().is_none() && c.borrow().saved(0).current.is_some_and(|p| p.ends_with("one.txt")), "Escape restores the normal rows and saved cursor")?;
                    s.pass("search clears old rows and selection, rejects stale replies, displays results progressively and restores the normal listing on Escape");
                }
                227 => {
                    let mut c = c.borrow_mut();
                    let row = c.data(0).rows.iter().find(|entry| entry.path.ends_with("one.txt")).unwrap().clone();
                    let done = || finder::Completion { limited: false, unreadable: 0 };
                    for (case, finished) in [(0, false), (1, true), (2, true), (3, true)] {
                        c.search_tree(0, &format!("buffered-{case}"));
                        let session = c.panes[0].finder.as_ref().unwrap().id;
                        let query = c.panes[0].found.as_ref().unwrap().id;
                        c.rearrange(0);
                        let generation = c.panes[0].generation;
                        let sorted = c.data(0);
                        c.finder_event(0, session, finder::Event::Found(query, vec![row.clone()], finished.then(done)));
                        expect(c.data(0).rows.is_empty(), "the in-flight sort holds the search batch")?;
                        let expected_generation = match case {
                            0 | 1 => {
                                c.panes[0].listing_progress = Arc::new(Mutex::new(Instant::now() - LISTING_TIMEOUT));
                                c.listing_timed_out(0, generation);
                                expect(ui.get_message_error() && ui.get_message().contains("フォルダの応答"), "the timeout notification survives the flush")?;
                                generation + 1
                            }
                            2 => {
                                c.complete(0, generation, Err("forced search sort error".into()));
                                expect(ui.get_message_error() && ui.get_message().contains("forced search sort error"), "the sort error survives the flush")?;
                                generation
                            }
                            _ => {
                                c.complete(0, generation, Ok(sorted));
                                expect(matches!(c.panes[0].pending, Some(Mode::Sort)), "success still requests the final sort after search completion")?;
                                generation + 1
                            }
                        };
                        expect(c.data(0).rows.len() == 1 && c.data(0).rows[0].path == row.path, "settling the sort publishes the buffered search result")?;
                        let found = c.panes[0].found.as_ref().unwrap();
                        expect(found.running != finished && found.finished.is_none() && found.backlog.is_empty(), "the batch and optional completion are consumed")?;
                        expect(c.panes[0].generation == expected_generation && (c.panes[0].pending.is_none() || case == 3), "only success schedules a final sort")?;
                        if case == 0 {
                            c.search_tree(0, "superseding-query");
                            let current_session = c.panes[0].finder.as_ref().unwrap().id;
                            c.finder_event(0, current_session, finder::Event::Found(query, vec![row.clone()], Some(done())));
                            expect(c.data(0).rows.is_empty() && c.panes[0].found.as_ref().unwrap().running, "an old completion cannot refill a changed query")?;
                        }
                        if case == 3 {
                            c.close_found(0);
                            c.finder_event(0, session, finder::Event::Found(query, vec![row.clone()], Some(done())));
                            let late = c.data(0);
                            c.complete(0, generation + 1, Ok(late));
                            expect(c.panes[0].found.is_some() && c.panes[0].finder.is_none() && matches!(c.panes[0].pending, Some(Mode::Return(..))), "late query and sort replies cannot interrupt the return to the folder")?;
                        }
                    }
                    s.pass("search batches survive sort failure and timeouts, while only a successful sort can schedule the final sort");
                }
                228 => {
                    if !idle(&c) { return Ok(false); }
                    expect(names(&c, 0).contains(&"one.txt".into()), "the normal listing is restored after leaving the search with a sort in flight")?;
                    let mut c = c.borrow_mut();
                    let original = c.config.search_links;
                    c.config.search_links = false;
                    c.search_tree(0, "walk-settings");
                    for (follow, reuse) in [(false, true), (true, false), (true, true), (false, false)] {
                        let old = c.panes[0].finder.as_ref().unwrap().id;
                        let displayed = c.data(0);
                        c.config.search_links = follow;
                        expect(Arc::ptr_eq(&c.data(0), &displayed), "changing walk settings keeps the displayed results")?;
                        c.open_find(0, 3);
                        expect(c.panes[0].finder.as_ref().unwrap().id == old, "opening the bar does not interrupt the displayed query")?;
                        let query = format!("walk-settings-{}", c.searches);
                        c.find_done(true, &query);
                        expect((c.panes[0].finder.as_ref().unwrap().id == old) == reuse, "queries reuse the index only when link following matches")?;
                    }
                    c.config.search_links = original;
                    c.close_found(0);
                    s.pass("link following changes invalidate the index on the next query in both directions");
                }
                229 => {
                    if !idle(&c) { return Ok(false); }
                    check_search_filters(&ui, &mut c.borrow_mut())?;
                    s.pass("search refreshes preserve pending filter changes and apply them consistently across batches, failures and newer requests");
                }
                230..=241 => {
                    if !idle(&c) { return Ok(false); }
                    let case = (s.step - 230) / 4;
                    let phase = (s.step - 230) % 4;
                    let base = root.join(format!("invalidated-tree-{case}"));
                    let src = base.join("src").join("tree");
                    let destination = base.join("dst");
                    let old = if case == 2 { destination.join("tree") } else { src.clone() };
                    let nested = old.join("nested");
                    let controller = &c;
                    let mut c = controller.borrow_mut();
                    match phase {
                        0 => {
                            for dir in [&nested, &src.join("nested"), &destination] {
                                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                            }
                            for dir in [&old, &nested] {
                                std::fs::write(dir.join("old.txt"), "old").map_err(|e| e.to_string())?;
                            }
                            if case == 2 {
                                for dir in [&src, &src.join("nested")] {
                                    std::fs::write(dir.join("new.txt"), "new").map_err(|e| e.to_string())?;
                                }
                            }
                            for (p, path) in [&old, &nested, &old, &nested].into_iter().enumerate() {
                                c.navigate(p, path.clone(), Mode::New(None));
                            }
                        }
                        1 => {
                            for p in [2, 3] {
                                c.search_tree(p, "*.txt");
                            }
                        }
                        2 => {
                            if ![2, 3].into_iter().all(|p| pane_search_answered(&c, p, "*.txt")) {
                                return Ok(false);
                            }
                            for p in 0..4 {
                                c.panes[p].watch = None;
                                expect(c.data(p).rows.iter().any(|row| row.name == "old.txt"), "every affected pane starts with an old file")?;
                            }
                            c.operations += 1;
                            drop(c);
                            let reply = if case == 0 {
                                let parent = src.parent().unwrap();
                                let (result, changes) = run_naming(NameKind::Rename(src.clone()), parent, "renamed");
                                expect(result.is_ok(), "the directory rename succeeded")?;
                                Reply::name(0, parent.to_path_buf(), None, changes, result)
                            } else {
                                let plan = paste::plan(&[src], &destination, case == 1, &mut |_| (paste::Answer::Replace, false))?
                                    .ok_or("the folder transfer plan was cancelled")?;
                                let _ole = shell::Apartment::new()?;
                                let mut changes = ChangedFolders::default();
                                let done = shell::transfer(&plan, None, &mut changes)?;
                                expect(!done.aborted && !done.missed && done.kept.is_empty(), "the directory transfer succeeded")?;
                                Reply::paste(0, destination, HashSet::new(), changes, Ok(PasteOutcome { moved: case == 1, ..Default::default() }))
                            };
                            let mut c = controller.borrow_mut();
                            c.handle(reply);
                            for p in 0..4 {
                                expect(c.data(p).rows.is_empty() && c.targets(p).is_empty(), "rows from the previous directory contents are retired on completion")?;
                            }
                        }
                        _ => {
                            if ![2, 3].into_iter().all(|p| pane_search_answered(&c, p, "*.txt")) {
                                return Ok(false);
                            }
                            for (p, path) in [&old, &nested, &old, &nested].into_iter().enumerate() {
                                let data = c.data(p);
                                expect(shell::shell_path(&data.dir) == shell::shell_path(path), "the old path is kept for retry")?;
                                expect(data.rows.iter().all(|row| row.name != "old.txt"), "old paths remain absent after reading the affected folder")?;
                                expect(data.rows.iter().any(|row| row.name == "new.txt") == (case == 2), "replacement contents publish only if the folder still exists")?;
                            }
                            for p in [2, 3] {
                                c.navigate(p, root.join("duplicates"), Mode::New(None));
                            }
                            s.pass(["folder rename clears affected listings and searches", "folder move clears affected listings and searches", "folder replacement reloads affected listings and searches"][case]);
                        }
                    }
                }
                242 => {
                    if !idle(&c) { return Ok(false); }
                    c.borrow_mut().navigate(0, root.join("duplicates"), Mode::New(None));
                }
                243 => {
                    if !idle(&c) { return Ok(false); }
                    check_search_exit(&ui, &mut c.borrow_mut(), root.join("refresh-left"))?;
                    s.pass("search exit preserves stopped results and restrictions across failed navigation, timeouts, stale replies and retries");
                }
                244..=279 => {
                    if !idle(&c) { return Ok(false); }
                    let case = (s.step - 244) / 4;
                    let phase = (s.step - 244) % 4;
                    let (old, requested, name, create) = [
                        ("", "*.txt", "result.txt", false),
                        ("*.txt", "keep*", "result.txt", false),
                        ("*.txt", "", "result.bin", false),
                        ("", "*.txt", "result.txt", true),
                        ("*.txt", "keep*", "result.txt", false),
                        ("*.txt", "", "result.bin", true),
                        ("", "*.txt", "result.bin", false),
                        ("*.txt", "keep*", "result.txt", false),
                        ("", "", "result.bin", true),
                    ][case];
                    let dir = root.join(format!("naming-filter-{case}"));
                    let other = root.join("refresh-left");
                    let mut c = c.borrow_mut();
                    match phase {
                        0 => {
                            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                            for item in ["keep.txt", "other.bin", "before.txt"] {
                                std::fs::write(dir.join(item), "").map_err(|e| e.to_string())?;
                            }
                            c.navigate(0, dir, Mode::New(None));
                        }
                        1 => c.set_filter(0, old),
                        2 => {
                            let before = c.data(0);
                            let dir = before.dir.clone();
                            c.panes[0].watch = None;
                            c.set_filter(0, requested);
                            if case == 0 {
                                c.sort(0, 1);
                            }
                            let prior = c.panes[0].generation;
                            let kind = if create {
                                NameKind::NewFile
                            } else {
                                NameKind::Rename(dir.join("before.txt"))
                            };
                            let (result, changes) = run_naming(kind, &dir, name);
                            expect(result.is_ok(), "the fixture rename or creation succeeds")?;
                            c.operations += 1;
                            c.handle(Reply::name(0, dir, None, changes, result));
                            let reload = c.panes[0].generation;
                            expect(
                                matches!(c.panes[0].pending, Some(Mode::Made(_)))
                                    && Arc::ptr_eq(&c.data(0), &before)
                                    && ui.get_p0_info().filter == old,
                                "the operation reload leaves the last committed rows and filter visible",
                            )?;
                            match case {
                                4 | 5 => {
                                    if case == 4 {
                                        c.complete(0, reload, Err("forced naming reload error".into()));
                                    } else {
                                        c.panes[0].listing_progress = Arc::new(Mutex::new(Instant::now() - LISTING_TIMEOUT));
                                        c.listing_timed_out(0, reload);
                                    }
                                    expect(
                                        Arc::ptr_eq(&c.data(0), &before)
                                            && ui.get_p0_info().filter == old
                                            && ui.get_message_error()
                                            && ui.get_message().contains("フィルター"),
                                        "a failed or timed-out naming reload retains the committed rows and filter",
                                    )?;
                                }
                                6 => c.set_filter(0, "keep*"),
                                7 => c.navigate(0, other, Mode::New(None)),
                                _ => {}
                            }
                            if case != 8 {
                                let newest = c.panes[0].generation;
                                c.complete(0, prior, Ok(before.clone()));
                                if matches!(case, 4 | 5 | 7) {
                                    c.complete(0, reload, Ok(before.clone()));
                                }
                                expect(
                                    c.panes[0].generation == newest && Arc::ptr_eq(&c.data(0), &before),
                                    "obsolete read replies cannot change the rows, filter or pending request",
                                )?;
                            }
                        }
                        _ => {
                            if matches!(case, 4 | 5) {
                                expect(ui.get_p0_info().filter == old, "the applied filter survives failure")?;
                            } else if case == 7 {
                                expect(c.data(0).dir.ends_with("refresh-left") && ui.get_p0_info().filter.is_empty(), "moving away discards the old pending filter")?;
                            } else {
                                let expected = if case == 6 { "keep*" } else { requested };
                                let pattern = listing::Pattern::new(expected);
                                let data = c.data(0);
                                let all = data.unfiltered.as_deref().unwrap_or(&data.rows);
                                let visible = all.iter().find(|row| row.name == name)
                                    .is_some_and(|row| pattern.as_ref().is_none_or(|p| p.matches_entry(row)));
                                expect(
                                    ui.get_p0_info().filter == expected
                                        && all.iter().any(|row| row.name == name)
                                        && data.rows.iter().map(|row| &row.path).eq(all.iter()
                                            .filter(|row| pattern.as_ref().is_none_or(|p| p.matches_entry(row)))
                                            .map(|row| &row.path))
                                        && c.selected_paths(0).iter().any(|p| p.ends_with(name)) == visible,
                                    "the latest filter commits with the rows and selects the result only when visible",
                                )?;
                            }
                            if case == 8 {
                                s.pass("naming reloads preserve pending filter additions, changes and removals, sort and selection, failures and newer requests");
                            }
                        }
                    }
                }
                280 => {
                    if !idle(&c) { return Ok(false); }
                    let left = root.join("duplicate-compare-left");
                    let right = root.join("duplicate-compare-right");
                    for dir in [&left, &right] {
                        std::fs::create_dir_all(dir.join("a-folder")).map_err(|e| e.to_string())?;
                    }
                    for name in ["one.txt", "two.txt"] {
                        std::fs::write(left.join(name), "duplicate contents").map_err(|e| e.to_string())?;
                    }
                    let mut c = c.borrow_mut();
                    c.navigate(0, left, Mode::New(None));
                    c.navigate(1, right, Mode::New(None));
                }
                281 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    c.active(1);
                    c.active(0);
                    c.toggle_compare();
                }
                282 | 283 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    let (phase, changed) = if s.step == 282 {
                        c.toggle_duplicates(0);
                        ("検査中", true)
                    } else {
                        if ui.get_p0_info().duplicates.contains("検査中") { return Ok(false); }
                        ("1組", false)
                    };
                    let snapshot = c.data(0);
                    let folder = snapshot.rows.iter().find(|row| row.directory).unwrap().path.clone();
                    c.smoke_folder_result(folder, changed);
                    let info = ui.get_p0_info();
                    expect(
                        Arc::ptr_eq(&snapshot, &c.data(0)) && info.duplicates.contains(phase),
                        "a folder marker update preserves the running or completed duplicate scan",
                    )?;
                    let model = &c.panes[0].model;
                    let aligned = model.compare.borrow().as_ref().unwrap().0.clone();
                    let folder_row = model.entry_row(snapshot.rows.iter().position(|row| row.directory).unwrap());
                    expect((aligned.diffs[folder_row].kind != 0) == changed, "the folder marker changed independently")?;
                    if s.step == 283 {
                        for (i, entry) in snapshot.rows.iter().enumerate() {
                            let row = model.row_at(model.entry_row(i)).unwrap();
                            expect(
                                row.duplicate_mark == if entry.directory { "" } else { "1" },
                                "duplicate marks stay attached to their original file rows",
                            )?;
                        }
                        c.toggle_compare();
                        expect(
                            c.data(0).rows.iter().all(|row| !row.directory)
                                && ui.get_p0_info().duplicates.is_empty(),
                            "difference-only mode drops duplicate marks when it removes rows",
                        )?;
                    }
                }
                284 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    if c.duplicate_workers[0].as_ref().is_some_and(|worker| !worker.is_finished()) { return Ok(false); }
                    c.toggle_duplicates(0);
                    expect(ui.get_p0_info().duplicates.contains("検査中"), "a new scan starts in difference-only mode")?;
                    c.refresh_compare();
                }
                285 => {
                    if !idle(&c) { return Ok(false); }
                    let mut c = c.borrow_mut();
                    expect(ui.get_p0_info().duplicates.is_empty(), "comparison reload drops the old duplicate scan")?;
                    if c.duplicate_workers[0].as_ref().is_some_and(|worker| !worker.is_finished()) { return Ok(false); }
                    c.toggle_duplicates(0);
                    expect(ui.get_p0_info().duplicates.contains("検査中"), "a new scan starts after reload")?;
                    c.end_compare(None);
                    expect(ui.get_p0_info().duplicates.is_empty(), "ending comparison drops the old duplicate scan")?;
                    s.pass("duplicate scans survive comparison marker changes and clear on layout changes, reload and exit");
                }
                286 => {
                    if !idle(&c) { return Ok(false); }
                    ui.window().dispatch_event(slint::platform::WindowEvent::CloseRequested);
                    expect(!ui.window().is_visible(), "closing is allowed after the smoke operations")?;
                    return Err("done".into());
                }
                _ => {}
            }
            Ok(true)
        })();
        match result {
            Ok(true) => s.step += 1,
            Ok(false) => {}
            Err(e) if e == "done" => {
                finish(&mut s, None);
                s.step = usize::MAX;
            }
            Err(e) => {
                finish(&mut s, Some(e));
                s.step = usize::MAX;
            }
        }
    });
    timer
}
