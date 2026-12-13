use super::{
    CONTROLLER, ChangedFolders, Controller, FilterChange, Mode, Reply, Saved, finder, listing,
    post, shell,
};
use crate::listing::{Entry, Selection};
use crate::rows::{Snapshot, Special};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// Typing in the recursive search bar: the query runs once the keys pause this long.
const TYPING: Duration = Duration::from_millis(120);

#[derive(Default)]
pub(super) struct SearchWorkers(Vec<std::thread::JoinHandle<()>>);

impl SearchWorkers {
    fn start<T>(&mut self, spawn: impl FnOnce() -> (T, std::thread::JoinHandle<()>)) -> Option<T> {
        // A cancelled walk can stay blocked in I/O. Count it until it actually exits.
        self.0.retain(|worker| !worker.is_finished());
        if self.0.len() >= 2 {
            return None;
        }
        let (finder, worker) = spawn();
        self.0.push(worker);
        Some(finder)
    }
}

pub(super) struct Session {
    pub(super) id: u64,
    pub(super) finder: Option<finder::Finder>,
    root: PathBuf,
    show_hidden: bool,
    follow_links: bool,
    pending_query: Option<(u64, listing::Pattern)>,
    /// Too many items to keep in memory: queries run on Enter only.
    pub(super) overflow: bool,
}

impl Session {
    fn uses(&self, show_hidden: bool, follow_links: bool) -> bool {
        self.show_hidden == show_hidden && self.follow_links == follow_links
    }
}
/// Search results of query `id`; they grow while the walk runs.
pub(super) struct Found {
    pub(super) id: u64,
    pub(super) text: String,
    pub(super) root: PathBuf,
    /// The folder view to return to.
    saved: Saved,
    special: Option<Special>,
    /// Results not in the list yet: they wait while a sort or filter job is in flight,
    /// because that job's snapshot would replace them.
    pub(super) backlog: Vec<Entry>,
    pub(super) running: bool,
    /// The query is answered: sort once the backlog is in, retaining incomplete status.
    pub(super) finished: Option<finder::Completion>,
    /// A fresh walk for the same query retains its rows until new results arrive.
    pub(super) replace: bool,
}
/// The find bar is open for `pane`.
pub(super) struct Finding {
    pane: usize,
    /// 1 search (Ctrl+F), 2 filter (Ctrl+Shift+F), 3 recursive search (Ctrl+Alt+Shift+F).
    mode: i32,
    /// Entry the incremental search starts from.
    origin: usize,
    /// The filter before the bar opened, put back when it is cancelled.
    filter: Option<String>,
}

impl Controller {
    /// The find bar for pane `p`, in `Finding::mode`.
    pub(super) fn open_find(&mut self, p: usize, mode: i32) {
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
        if mode == 3 && self.panes[p].found.is_none() {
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
    pub(super) fn find_edited(&mut self, text: &str) {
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
    pub(super) fn find_done(&mut self, ok: bool, text: &str) {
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
                self.query(finding.pane, text, false);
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
    pub(super) fn find_next_typing(&mut self, forward: bool) {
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
    pub(super) fn find_next(&mut self, p: usize, forward: bool) {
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
    /// Requests a new filter for pane `p` (empty text clears it).
    pub(super) fn set_filter(&mut self, p: usize, text: &str) {
        self.apply_filter(p, text);
    }
    pub(super) fn filter_message(&self, p: usize, had: bool) {
        match &self.panes[p].filter {
            Some((text, _)) => self.message(format!("フィルター: {text}（Esc で解除）")),
            None if had => self.message("フィルターを解除しました"),
            None => {}
        }
    }
    pub(super) fn restore_filter_input(&self, p: usize) {
        if self
            .finding
            .as_ref()
            .is_some_and(|f| f.pane == p && f.mode == 2)
            && let Some(ui) = self.ui.upgrade()
        {
            let text = self.panes[p].filter.as_ref().map_or("", |(text, _)| text);
            ui.set_find_text(text.into());
            ui.invoke_reset_find_input();
        }
    }

    /// The pending request owns the new filter until its listing is ready.
    fn apply_filter(&mut self, p: usize, text: &str) {
        if self.compare_side(p).is_some() {
            return;
        }
        let filter = listing::Pattern::new(text).map(|f| (text.trim().to_string(), f));
        let pane = &mut self.panes[p];
        let requested = pane
            .pending_filter
            .as_ref()
            .map_or(&pane.filter, FilterChange::desired);
        if *requested == filter {
            return;
        }
        match &pane.pending {
            Some(mode) if !matches!(mode, Mode::Sort) => {
                pane.pending_filter = Some(FilterChange::Queued(filter));
            }
            _ => self.rearrange_with_filter(p, Some(filter)),
        }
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
        let show_hidden = self.config.show_hidden[p];
        let follow_links = self.config.search_links;
        if !fresh
            && self.panes[p]
                .finder
                .as_ref()
                .is_some_and(|s| s.root == root && s.uses(show_hidden, follow_links))
        {
            return true;
        }
        self.searches += 1;
        let id = self.searches;
        self.panes[p].finder = Some(Session {
            id,
            finder: None,
            root,
            show_hidden,
            follow_links,
            pending_query: None,
            overflow: false,
        });
        self.start_search_worker(p);
        true
    }

    fn start_search_worker(&mut self, p: usize) {
        let pane = &mut self.panes[p];
        let Some(session) = pane.finder.as_mut().filter(|s| s.finder.is_none()) else {
            return;
        };
        let id = session.id;
        let Some(finder) = pane.search_workers.start(|| {
            finder::Finder::start(
                session.root.clone(),
                session.show_hidden,
                session.follow_links,
                self.index_limit,
                move |event| post(Reply::Finder(p, id, event)),
            )
        }) else {
            return;
        };
        if let Some((id, pattern)) = session.pending_query.take() {
            finder.query(id, pattern);
        }
        session.finder = Some(finder);
    }

    pub(super) fn start_waiting_search_workers(&mut self) {
        for p in 0..self.panes.len() {
            self.start_search_worker(p);
        }
    }
    /// Walks the tree again (F5, Alt+Z) and searches `text`.
    pub(super) fn search_tree(&mut self, p: usize, text: &str) {
        self.query(p, text, true);
    }

    /// A changed folder affects a walk rooted there or a walk that supplied the
    /// mutated result, including results reached by following links.
    pub(super) fn invalidate_searches(
        &mut self,
        changes: &ChangedFolders,
        indexed_root: Option<&Path>,
    ) {
        let indexed_root = indexed_root.map(shell::shell_path);
        let affected = |root: &Path| {
            indexed_root.as_ref() == Some(&shell::shell_path(root)) || changes.affects_search(root)
        };
        let last_query = self.tree_search.clone();
        for p in 0..self.panes.len() {
            let pane = &mut self.panes[p];
            if let Some(found) = pane.found.as_ref().filter(|found| affected(&found.root)) {
                let text = found.text.clone();
                if changes.invalidates(&found.root) {
                    self.clear_listing_rows(p);
                }
                if self.panes[p]
                    .pending
                    .as_ref()
                    .is_none_or(|mode| matches!(mode, Mode::Sort))
                {
                    self.search_tree(p, &text);
                }
            } else if pane
                .finder
                .as_ref()
                .is_some_and(|session| affected(&session.root))
            {
                pane.finder = None;
            }
        }
        self.tree_search = last_query;
    }
    /// Typing in the recursive search bar: the query waits for a pause in the keys.
    /// Past the index limit every query reads the disk, so it waits for Enter.
    fn query_typed(&mut self, p: usize, text: &str) {
        if self.panes[p].finder.as_ref().is_some_and(|s| {
            s.overflow && s.uses(self.config.show_hidden[p], self.config.search_links)
        }) {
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
                        c.query(p, &text, false);
                    }
                }
            });
    }
    /// Shows what matches `text` below the folder in pane `p`; empty text goes back.
    fn query(&mut self, p: usize, text: &str, fresh: bool) {
        let text = text.trim();
        let Some(pattern) = listing::Pattern::new(text) else {
            self.close_found(p);
            return;
        };
        let same_query = self.panes[p].found.as_ref().is_some_and(|f| f.text == text);
        let session = self.panes[p].finder.as_ref();
        let same_walk_settings =
            session.map(|s| s.uses(self.config.show_hidden[p], self.config.search_links));
        if same_query
            && !fresh
            && same_walk_settings == Some(true)
            && session.is_some_and(|s| !s.overflow)
        {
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
        if !self.session(p, fresh) {
            return;
        }
        self.searches += 1;
        let id = self.searches;
        self.tree_search = text.to_string();
        let (dir, saved) = (self.data(p).dir.clone(), self.saved(p));
        let pane = &mut self.panes[p];
        if let Some(session) = &mut pane.finder {
            if let Some(finder) = &session.finder {
                finder.query(id, pattern);
            } else {
                session.pending_query = Some((id, pattern));
            }
        }
        let filter_change = if same_query && same_walk_settings != Some(false) {
            pane.pending_filter
                .take()
                .map(|change| change.desired().clone())
        } else {
            None
        };
        // A sort in flight is of the old results: its reply is dropped by the new generation.
        pane.invalidate_listing();
        pane.pending = None;
        pane.stale = false;
        match &mut pane.found {
            Some(found) => {
                found.id = id;
                found.text = text.to_string();
                found.backlog.clear();
                found.running = true;
                found.finished = None;
                found.replace = same_query;
            }
            None => {
                pane.filter = None;
                pane.found = Some(Found {
                    id,
                    text: text.to_string(),
                    root: dir,
                    saved,
                    special: pane.model.special.get(),
                    backlog: Vec::new(),
                    running: true,
                    finished: None,
                    replace: false,
                });
            }
        }
        if !same_query {
            let model = &pane.model;
            let volume = model.data.borrow().volume.clone();
            let root = pane.found.as_ref().unwrap().root.clone();
            let filter = pane.filter.as_ref().map(|(_, filter)| filter);
            let snapshot = Snapshot::with_filter(root, Vec::new(), volume, filter);
            model
                .special
                .set((snapshot.offset() == 1).then_some(Special::Parent));
            *model.selection.borrow_mut() = Selection::default();
            *model.data.borrow_mut() = Arc::new(snapshot);
            model.page_start.set(0);
            model.notify.reset();
        }
        if filter_change.is_some() {
            // Reuse the listing transaction. New batches wait for its commit or failure,
            // then use the same applied condition as the rows already on screen.
            self.rearrange_with_filter(p, filter_change);
        } else {
            self.busy(p, true);
        }
        self.repaint(p);
    }
    /// Leaves the search results for the folder as it was (Esc, "..", Backspace).
    pub(super) fn close_found(&mut self, p: usize) {
        let Some(found) = &self.panes[p].found else {
            self.stop_search(p);
            return;
        };
        let (root, saved, special) = (found.root.clone(), found.saved.clone(), found.special);
        if found.running {
            self.message("検索を中止しました");
        }
        self.navigate(p, root, Mode::Return(saved, special));
    }

    /// Stop accepting search replies while the displayed results await a folder listing.
    pub(super) fn stop_search(&mut self, p: usize) {
        if self
            .finding
            .as_ref()
            .is_some_and(|f| f.pane == p && f.mode == 3)
        {
            self.typing.stop();
        }
        let pane = &mut self.panes[p];
        pane.finder = None;
        if let Some(found) = &mut pane.found {
            found.running = false;
            found.backlog.clear();
            found.finished = None;
            found.replace = false;
        }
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
        self.flush_found(p, true);
    }
    /// Publish buffered results once no listing request can replace their snapshot.
    /// After a failed sort, finish the query without immediately submitting another sort.
    pub(super) fn flush_found(&mut self, p: usize, sort_on_completion: bool) {
        let pane = &mut self.panes[p];
        if pane.pending.is_some() {
            return;
        }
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
            let volume = model.data.borrow().volume.clone();
            let snapshot = Snapshot::with_filter(root, batch, volume, filter);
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
                        "{message}（{}フォルダで確認できない項目があり、結果は不完全です）",
                        completion.unreadable
                    ));
                } else {
                    self.message(message);
                }
                if sort_on_completion {
                    // The final sort; its reply ends the busy state.
                    self.rearrange(p);
                } else {
                    self.busy(p, false);
                }
            }
            None => self.busy(p, running),
        }
        self.repaint(p);
    }

    pub(super) fn finder_event(&mut self, p: usize, session: u64, event: finder::Event) {
        let Some(current) = self.panes[p].finder.as_mut().filter(|s| s.id == session) else {
            return;
        };
        match event {
            finder::Event::Found(id, batch, done) => self.found(p, id, batch, done),
            finder::Event::Overflow => {
                current.overflow = true;
                // A keystroke may already have queued a search before the walk overflowed.
                if self
                    .finding
                    .as_ref()
                    .is_some_and(|f| f.pane == p && f.mode == 3)
                {
                    self.typing.stop();
                }
                self.message(format!(
                    "{}件を超えるため入力中の絞り込みを止めました。Enter で検索します",
                    self.index_limit
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn search_slots_stay_occupied_until_workers_exit() {
        let mut workers = SearchWorkers::default();
        let (unblock, blocked) = mpsc::channel::<()>();
        let first = workers.start(|| {
            (
                (),
                std::thread::spawn(move || {
                    let _ = blocked.recv();
                }),
            )
        });
        assert!(first.is_some());
        let (unblock_last, blocked_last) = mpsc::channel::<()>();
        let second = workers.start(|| {
            (
                (),
                std::thread::spawn(move || {
                    let _ = blocked_last.recv();
                }),
            )
        });
        assert!(second.is_some());
        assert!(
            workers
                .start::<()>(|| panic!("no slot available"))
                .is_none()
        );

        drop(unblock);
        // Wait for termination here in the test. Production only checks is_finished.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !workers.0[0].is_finished() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(workers.start(|| ((), std::thread::spawn(|| {}))).is_some());
        assert_eq!(workers.0.len(), 2);
        drop(unblock_last);
    }
}
