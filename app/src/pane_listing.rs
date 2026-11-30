use super::{Mode, Pane, Saved};
use crate::{
    listing::Selection,
    rows::{Snapshot, Special},
};
use std::sync::Arc;

impl Pane {
    pub(super) fn apply_listing(
        &mut self,
        mode: Mode,
        old: Saved,
        data: &Arc<Snapshot>,
    ) -> (Option<usize>, Option<Special>) {
        let changed = old.path != data.dir;
        let old_current = self.model.selection.borrow().current;
        // Opened with no item to show: the cursor starts on "..".
        let entered = matches!(&mode, Mode::New(None));
        let made = matches!(&mode, Mode::Made(_));
        // A focus-triggered reload can finish between the two clicks. Keep the
        // existing TouchAreas when each row still represents the same item;
        // resetting the model would discard their press/double-click state.
        let same_rows = {
            let model = &self.model;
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
        *self.model.compare.borrow_mut() = None;
        let restore = self.restore_listing_selection(mode, old, data, changed);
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
        let drives = self.model.drives.borrow().len();
        let special = if data.offset() == 1 && data.rows.is_empty() {
            Some(Special::Parent)
        } else if made {
            None
        } else if changed {
            (entered && data.offset() == 1).then_some(Special::Parent)
        } else {
            self.model.special.get().filter(|s| match s {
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
        self.model.special.set(special);
        *self.model.selection.borrow_mut() = selection;
        *self.model.data.borrow_mut() = data.clone();
        if changed {
            self.model.page_start.set(0);
        }
        let page_changed = self.model.show_page_of(self.model.page_start.get());
        if !same_rows || page_changed {
            self.model.notify.reset();
        }
        if self.back.len() > 64 {
            self.back.remove(0);
        }
        if self.forward.len() > 64 {
            self.forward.remove(0);
        }
        (reveal, special)
    }

    fn restore_listing_selection(
        &mut self,
        mode: Mode,
        old: Saved,
        data: &Snapshot,
        changed: bool,
    ) -> Option<Saved> {
        match mode {
            Mode::Back => {
                let saved = self.back.pop();
                self.forward.push(old);
                saved
            }
            Mode::Forward => {
                let saved = self.forward.pop();
                self.back.push(old);
                saved
            }
            Mode::Refresh | Mode::Automatic | Mode::Sort => Some(old),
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
                    Some(old)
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
                if !changed {
                    return Some(old);
                }
                if !old.path.as_os_str().is_empty() {
                    self.back.push(old);
                    self.forward.clear();
                }
                focus.map(|path| Saved {
                    path: data.dir.clone(),
                    selection: Selection::only([path.clone()]),
                    current: Some(path),
                    anchor: None,
                })
            }
        }
    }
}
