use super::{CONTROLLER, Controller, Mode, compare};
use crate::listing::Selection;
use crate::rows::{Slot, Snapshot, Special};
use std::{
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::Duration,
};

const MAX_FOLDER_WORKERS: usize = 2;

/// Kept across comparison sessions so a cancelled scan blocked in I/O still occupies a slot.
#[derive(Default)]
pub(super) struct FolderWorkers(Vec<JoinHandle<()>>);

/// Ctrl+Shift+D: two panes compared row by row.
pub(super) struct Comparing {
    /// Old ("-", left / upper) and new ("+") pane.
    pub(super) panes: [usize; 2],
    /// Second Ctrl+Shift+D: rows that are the same are left out.
    only_diff: bool,
    /// The listings as loaded; the panes show the rows the comparison keeps.
    base: [Arc<Snapshot>; 2],
    /// Sort order before the comparison, which shows both sides by name.
    sort: [(usize, bool); 2],
    /// A manual refresh commits its listings together.
    refresh: Option<[Option<Arc<Snapshot>>; 2]>,
    pub(super) checking: Option<FolderCheck>,
    matches: Option<Matches>,
    pub(super) counts: [usize; 4],
    pub(super) pending: usize,
    unreadable: usize,
}

struct Matches {
    pairs: Vec<[Option<usize>; 2]>,
    folders: compare::FolderStates,
}

type FolderPair = [Arc<PathBuf>; 2];
type FolderReply = (Arc<PathBuf>, compare::FolderResult);

pub(super) struct FolderCheck {
    stop: Arc<AtomicBool>,
    pairs: Arc<Mutex<std::vec::IntoIter<FolderPair>>>,
    show_hidden: [bool; 2],
    sender: Option<mpsc::Sender<FolderReply>>,
    results: mpsc::Receiver<FolderReply>,
    timer: slint::Timer,
}

impl FolderCheck {
    fn new(pairs: Vec<FolderPair>, show_hidden: [bool; 2]) -> Self {
        let (sender, results) = mpsc::channel();
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            pairs: Arc::new(Mutex::new(pairs.into_iter())),
            show_hidden,
            sender: Some(sender),
            results,
            timer: slint::Timer::default(),
        }
    }

    fn start_available(&mut self, workers: &mut FolderWorkers) {
        let Some(sender) = &self.sender else { return };
        workers.0.retain(|worker| !worker.is_finished());
        let remaining = self.pairs.lock().unwrap().len();
        if remaining == 0 {
            self.sender = None;
            return;
        }
        // A slow folder can occupy one worker while the other completes later rows.
        for _ in 0..remaining.min(MAX_FOLDER_WORKERS - workers.0.len()) {
            let (pairs, tx, stop) = (self.pairs.clone(), sender.clone(), self.stop.clone());
            let show_hidden = self.show_hidden;
            workers.0.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Some([a, b]) = pairs.lock().unwrap().next() else {
                        break;
                    };
                    let Some(result) = compare::compare_children(&a, &b, show_hidden, &stop) else {
                        break;
                    };
                    if tx.send((a, result)).is_err() {
                        break;
                    }
                }
            }));
        }
    }
}

impl Drop for FolderCheck {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        *self.pairs.lock().unwrap() = Vec::new().into_iter();
    }
}

impl Controller {
    pub(super) fn refresh_compare(&mut self) {
        let panes = self.compare.as_ref().unwrap().panes;
        if panes.iter().any(|&p| {
            matches!(
                self.panes[p].pending,
                Some(Mode::New(_) | Mode::Back | Mode::Forward | Mode::Return(..))
            )
        }) {
            self.message("フォルダの読み込み中です");
            return;
        }
        self.cancel_compare_refresh();
        self.compare.as_mut().unwrap().refresh = Some([None, None]);
        for p in panes {
            self.navigate(p, self.data(p).dir.clone(), Mode::CompareRefresh);
        }
    }

    pub(super) fn cancel_compare_refresh(&mut self) {
        let Some(c) = &mut self.compare else { return };
        if c.refresh.take().is_none() {
            return;
        }
        for p in c.panes {
            let pane = &mut self.panes[p];
            if matches!(pane.pending, Some(Mode::CompareRefresh)) {
                pane.invalidate_listing();
                pane.pending = None;
                pane.stale = false;
                pane.deadline.stop();
                self.busy(p, false);
            }
        }
    }

    pub(super) fn complete_compare_refresh(
        &mut self,
        p: usize,
        result: Result<Arc<Snapshot>, String>,
    ) {
        let data = match result {
            Ok(data) => data,
            Err(error) => {
                self.fail_compare_refresh();
                self.fail(format!("比較を更新できません: {error}"));
                return;
            }
        };
        let side = self.compare_side(p).unwrap();
        let c = self.compare.as_mut().unwrap();
        let refresh = c.refresh.as_mut().unwrap();
        refresh[side] = Some(data);
        if refresh.iter().any(Option::is_none) {
            return;
        }
        let panes = c.panes;
        let snapshots = c.refresh.take().unwrap().map(Option::unwrap);
        let stale = panes.map(|p| std::mem::take(&mut self.panes[p].stale));
        for (p, data) in panes.into_iter().zip(snapshots) {
            self.panes[p].pending = Some(Mode::Refresh);
            self.complete(p, self.panes[p].generation, Ok(data));
        }
        for (p, stale) in panes.into_iter().zip(stale) {
            if stale {
                self.navigate(p, self.data(p).dir.clone(), Mode::Automatic);
            }
        }
    }

    pub(super) fn fail_compare_refresh(&mut self) {
        self.cancel_compare_refresh();
        // The failed listings do not invalidate checks of the retained snapshots.
        self.recompare();
    }

    pub(super) fn compare_summary(&self, p: usize) -> String {
        match self.compare.as_ref().filter(|c| c.panes.contains(&p)) {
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
                let unreadable = if c.unreadable > 0 {
                    format!(" 確認不能 {}", c.unreadable)
                } else {
                    String::new()
                };
                format!("-{old} +{new} ≠{differ} ={same}{pending}{unreadable}{only}")
            }
            None => String::new(),
        }
    }

    pub(super) fn sync_compared_cursor(&self, p: usize) {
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

    /// Another folder ends the comparison; a reload compares the current pair again.
    pub(super) fn compare_listing_changed(
        &mut self,
        p: usize,
        changed: bool,
        data: &Arc<Snapshot>,
    ) {
        if let Some(side) = self.compare_side(p) {
            if changed {
                self.end_compare(Some(p));
            } else {
                if let Some(c) = &mut self.compare {
                    c.base[side] = data.clone();
                    c.matches = None;
                    c.checking = None;
                }
                self.recompare();
            }
        }
    }

    /// Ctrl+Shift+D: compare -> only the differences -> off.
    pub(super) fn toggle_compare(&mut self) {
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
            refresh: None,
            checking: None,
            matches: None,
            counts: [0; 4],
            pending: 0,
            unreadable: 0,
        });
        // Reuse each pane's full listing and show both sides by name.
        for p in panes {
            if (self.panes[p].column, self.panes[p].descending) != (0, false)
                || self.panes[p].filter.is_some()
                || self.panes[p].pending_filter.is_some()
            {
                self.panes[p].column = 0;
                self.panes[p].descending = false;
                self.rearrange(p);
            }
        }
        self.recompare();
        self.message("比較中（Ctrl+Shift+D で差分のみ、Esc で終了）");
    }
    pub(super) fn compare_side(&self, p: usize) -> Option<usize> {
        self.compare
            .as_ref()
            .and_then(|c| c.panes.iter().position(|&q| q == p))
    }

    pub(super) fn resume_compare_alignment(&mut self, p: usize) {
        if self
            .compare
            .as_ref()
            .is_some_and(|c| c.panes.contains(&p) && c.matches.is_none())
        {
            // The other pane may have committed a listing while this one was busy.
            // Keep the failed side's last successful snapshot when aligning the rows.
            self.recompare();
        }
    }

    /// Lines up the two listings again (after any reload of either side).
    fn recompare(&mut self) {
        let Some(c) = &mut self.compare else { return };
        if c.panes.iter().any(|&p| self.panes[p].pending.is_some()) {
            return;
        }
        let base = c.base.each_ref().map(|snapshot| snapshot.rows.as_slice());
        let paused = c.panes.iter().any(|&p| self.panes[p].wsl_paused);
        let matches = c.matches.get_or_insert_with(|| {
            let matches = compare::match_rows(base[0], base[1]);
            let pairs = compare::folder_pairs(base, &matches);
            // A child check would open paths under the paused WSL folder.
            let state = if paused {
                compare::FolderState::Checked(compare::FolderResult {
                    unreadable: true,
                    ..Default::default()
                })
            } else {
                compare::FolderState::Pending
            };
            let states = pairs.iter().map(|[a, _]| (a.clone(), state)).collect();
            if !paused && !pairs.is_empty() {
                let show_hidden = c.panes.map(|p| self.config.show_hidden[p]);
                let mut check = FolderCheck::new(pairs, show_hidden);
                check.start_available(&mut self.compare_workers);
                // Apply completed checks in order, batching bursts into one redraw.
                check.timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(40),
                    || {
                        if let Some(c) = CONTROLLER.with(|c| c.borrow().clone()) {
                            c.borrow_mut().apply_folder_checks();
                        }
                    },
                );
                c.checking = Some(check);
            }
            Matches {
                pairs: matches,
                folders: states,
            }
        });
        let incomplete = c.base.each_ref().map(|snapshot| snapshot.incomplete);
        let (mut aligned, shown) = compare::align(
            base,
            &matches.pairs,
            c.only_diff,
            &matches.folders,
            incomplete,
        );
        c.counts = aligned.counts;
        c.pending = aligned.pending;
        c.unreadable = aligned.unreadable;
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
            aligned.pairs = self.panes[panes[0]]
                .model
                .compare
                .borrow()
                .as_ref()
                .unwrap()
                .0
                .pairs
                .clone();
            let aligned = Rc::new(aligned);
            for (side, p) in panes.into_iter().enumerate() {
                *self.panes[p].model.compare.borrow_mut() = Some((aligned.clone(), side));
                self.paint(p);
            }
            return;
        }
        let aligned = Rc::new(aligned);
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
            let mut snapshot = Snapshot::new(
                base.dir.clone(),
                rows.into_iter().cloned().collect(),
                base.volume.clone(),
            );
            snapshot.incomplete = base.incomplete;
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
        let (
            Some(check),
            Some(Matches {
                folders: states, ..
            }),
        ) = (&mut c.checking, &mut c.matches)
        else {
            return;
        };
        check.start_available(&mut self.compare_workers);
        let mut updated = false;
        loop {
            match check.results.try_recv() {
                Ok((path, result)) => {
                    if result == compare::FolderResult::default() {
                        states.remove(&path);
                    } else {
                        states.insert(path, compare::FolderState::Checked(result));
                    }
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

    pub(super) fn smoke_folder_result(&mut self, path: Arc<PathBuf>, changed: bool) {
        // Deliver the check in this UI tick independently of real worker timing.
        let check = FolderCheck::new(Vec::new(), [false; 2]);
        check
            .sender
            .as_ref()
            .unwrap()
            .send((
                path,
                compare::FolderResult {
                    changed,
                    unreadable: false,
                },
            ))
            .unwrap();
        self.compare.as_mut().unwrap().checking = Some(check);
        self.apply_folder_checks();
    }

    /// Back to the folders as loaded. `keep`: a pane that opened another folder (its list
    /// is already the new one).
    pub(super) fn end_compare(&mut self, keep: Option<usize>) {
        self.cancel_compare_refresh();
        let Some(c) = self.compare.take() else { return };
        drop(c.checking);
        for (s, (p, base)) in c.panes.into_iter().zip(c.base).enumerate() {
            let model = &self.panes[p].model;
            *model.compare.borrow_mut() = None;
            if keep != Some(p) {
                self.restore_comparison_listing(p, base);
            }
            let pane = &mut self.panes[p];
            let order_changed = (pane.column, pane.descending) != c.sort[s];
            (pane.column, pane.descending) = c.sort[s];
            let current = pane.model.selection.borrow().current;
            if order_changed && (pane.pending.is_none() || matches!(pane.pending, Some(Mode::Sort)))
            {
                self.rearrange(p);
            } else if keep != Some(p)
                && let Some(i) = current
            {
                self.reveal(p, i);
            }
            self.paint(p);
        }
        self.message("比較を終了しました");
    }

    fn restore_comparison_listing(&self, p: usize, base: Arc<Snapshot>) {
        let pane = &self.panes[p];
        let model = &pane.model;
        let current = (model.special.get().is_none())
            .then(|| {
                model
                    .selection
                    .borrow()
                    .current
                    .and_then(|i| model.data.borrow().rows.get(i).map(|e| e.path.clone()))
            })
            .flatten();
        let base = if let Some((_, filter)) = &pane.filter
            && base.unfiltered.is_none()
        {
            let base = Arc::unwrap_or_clone(base);
            let mut filtered =
                Snapshot::with_filter(base.dir, base.rows, base.volume, Some(filter));
            filtered.incomplete = base.incomplete;
            let mut selection = model.selection.borrow_mut();
            *selection = Selection::only(
                filtered
                    .rows
                    .iter()
                    .filter(|e| selection.contains(&e.path))
                    .map(|e| e.path.clone()),
            );
            Arc::new(filtered)
        } else {
            base
        };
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn only_latest_check_starts_when_a_worker_slot_opens() {
        let mut workers = FolderWorkers::default();
        let mut release = Vec::new();
        for _ in 0..MAX_FOLDER_WORKERS {
            let (tx, rx) = mpsc::channel::<()>();
            release.push(tx);
            workers.0.push(std::thread::spawn(move || {
                let _ = rx.recv();
            }));
        }
        let pair = |name| [Arc::new(PathBuf::from(name)), Arc::new(PathBuf::new())];
        let mut old = FolderCheck::new(vec![pair("old")], [false; 2]);
        old.start_available(&mut workers);
        assert_eq!(workers.0.len(), MAX_FOLDER_WORKERS);
        let abandoned = old.pairs.clone();
        let stopped = old.stop.clone();
        drop(old);
        assert!(stopped.load(Ordering::Relaxed));
        assert_eq!(abandoned.lock().unwrap().len(), 0);

        let latest = pair("latest");
        let mut current = FolderCheck::new(vec![latest.clone()], [false; 2]);
        current.start_available(&mut workers);
        assert!(matches!(
            current.results.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        assert_eq!(workers.0.len(), MAX_FOLDER_WORKERS);

        drop(release.pop());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !workers.0.last().unwrap().is_finished() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        current.start_available(&mut workers);
        let (path, _) = current
            .results
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        assert_eq!(path, latest[0]);
        assert_eq!(workers.0.len(), MAX_FOLDER_WORKERS);
        assert!(!workers.0[0].is_finished());
    }
}
