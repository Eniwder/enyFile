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
    time::Duration,
};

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
    checking: Option<FolderCheck>,
    matches: Option<Matches>,
    pub(super) counts: [usize; 4],
    pub(super) pending: usize,
    unreadable: usize,
}

struct Matches {
    pairs: Vec<[Option<usize>; 2]>,
    folders: compare::FolderStates,
}

struct FolderCheck {
    stop: Arc<AtomicBool>,
    results: mpsc::Receiver<(Arc<PathBuf>, compare::FolderResult)>,
    timer: slint::Timer,
}

impl Drop for FolderCheck {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Controller {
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
            checking: None,
            matches: None,
            counts: [0; 4],
            pending: 0,
            unreadable: 0,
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
    pub(super) fn compare_side(&self, p: usize) -> Option<usize> {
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
        let base = c.base.each_ref().map(|snapshot| snapshot.rows.as_slice());
        let matches = c.matches.get_or_insert_with(|| {
            let matches = compare::match_rows(base[0], base[1]);
            let pairs = compare::folder_pairs(base, &matches);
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
                            let Some(result) =
                                compare::compare_children(&a, &b, show_hidden, &stop)
                            else {
                                break;
                            };
                            if tx.send((a, result)).is_err() {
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
            Matches {
                pairs: matches,
                folders: states,
            }
        });
        let (aligned, shown) = compare::align(base, &matches.pairs, c.only_diff, &matches.folders);
        c.counts = aligned.counts;
        c.pending = aligned.pending;
        c.unreadable = aligned.unreadable;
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
            let snapshot = Snapshot::new(
                base.dir.clone(),
                rows.into_iter().cloned().collect(),
                base.volume.clone(),
            );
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
        ) = (&c.checking, &mut c.matches)
        else {
            return;
        };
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
    /// Back to the folders as loaded. `keep`: a pane that opened another folder (its list
    /// is already the new one).
    pub(super) fn end_compare(&mut self, keep: Option<usize>) {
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
}
