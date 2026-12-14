//! The pane list as a Slint model: "..", the entries, then the drives, shown one page at
//! a time; comparing, the rows shared with the other pane instead.
use crate::{
    Row, compare, icons,
    listing::{self, Drive, Entry, Selection},
};
use slint::{Model, ModelNotify, ModelTracker};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

fn display_location(entry: &Entry) -> String {
    entry.location.replace('\\', "/")
}

pub type Positions = Arc<HashMap<Arc<PathBuf>, usize>>;
#[derive(Default, Clone)]
pub struct Snapshot {
    pub dir: PathBuf,
    pub rows: Vec<Entry>,
    pub positions: Positions,
    pub volume: Option<Arc<listing::Volume>>,
    pub incomplete: bool,
    /// All entries while a filter hides some, so changing the filter needs no disk read.
    pub unfiltered: Option<Arc<Vec<Entry>>>,
}
impl Snapshot {
    pub fn with_filter(
        dir: PathBuf,
        rows: Vec<Entry>,
        volume: Option<Arc<listing::Volume>>,
        filter: Option<&listing::Pattern>,
    ) -> Self {
        let Some(filter) = filter else {
            return Self::new(dir, rows, volume);
        };
        let shown = rows
            .iter()
            .filter(|e| filter.matches_entry(e))
            .cloned()
            .collect();
        let mut snapshot = Self::new(dir, shown, volume);
        snapshot.unfiltered = Some(Arc::new(rows));
        snapshot
    }

    pub fn new(dir: PathBuf, rows: Vec<Entry>, volume: Option<Arc<listing::Volume>>) -> Self {
        let positions = Arc::new(
            rows.iter()
                .enumerate()
                .map(|(i, e)| (e.path.clone(), i))
                .collect(),
        );
        Self {
            dir,
            rows,
            positions,
            volume,
            incomplete: false,
            unfiltered: None,
        }
    }
    /// The list shows a ".." row first whenever the folder has a parent.
    pub fn offset(&self) -> usize {
        self.dir.parent().is_some() as usize
    }
}
/// Where the cursor rests when it is not on an entry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Special {
    Parent,
    Drive(usize),
    /// Comparing: a row where only the other pane has an entry.
    Gap(usize),
}
/// What a model row shows.
pub enum Slot {
    Parent,
    Entry(usize),
    Drive(usize),
    Gap,
}
/// Model rows: ".." (when the folder has a parent), the entries, then the drives.
/// Selection works on entry indexes; the cursor can also rest on ".." or a drive.
/// Comparing, the rows are those of `compare` instead (no "..", no drives).
pub struct RowsModel {
    pub clipboard: RefCell<Arc<crate::clipmark::Files>>,
    /// Ctrl+Shift+D: the rows shared with the other pane, and this pane's side (0 old, 1 new).
    pub compare: RefCell<Option<(Rc<compare::Aligned>, usize)>>,
    pub duplicates: RefCell<Option<crate::duplicates::Scan>>,
    pub data: RefCell<Arc<Snapshot>>,
    pub selection: RefCell<Selection>,
    pub drives: RefCell<Arc<Vec<Drive>>>,
    /// The cursor is on ".." or a drive rather than on `selection.current`.
    pub special: Cell<Option<Special>>,
    /// The list is shown one page at a time: model rows are page-relative.
    pub page_start: Cell<usize>,
    pub page_size: Cell<usize>,
    /// Lower-case extension -> name color (Settings > カラー).
    pub ext_colors: RefCell<Arc<HashMap<String, slint::Color>>>,
    pub notify: ModelNotify,
    pub file_images: RefCell<HashMap<icons::Key, slint::Image>>,
}
impl RowsModel {
    pub(super) fn discard_stale_duplicates(&self) {
        let mut active = self.duplicates.borrow_mut();
        if active.as_ref().is_some_and(|scan| {
            !scan.matches(
                &self.data.borrow(),
                self.compare.borrow().as_ref().map(|(a, _)| a),
            )
        }) {
            active.take();
        }
    }

    pub fn slot(&self, row: usize) -> Option<Slot> {
        if let Some((aligned, side)) = &*self.compare.borrow() {
            return aligned
                .pairs
                .get(row)
                .map(|pair| pair[*side].map_or(Slot::Gap, Slot::Entry));
        }
        let data = self.data.borrow();
        let (offset, entries) = (data.offset(), data.rows.len());
        if row < offset {
            Some(Slot::Parent)
        } else if row < offset + entries {
            Some(Slot::Entry(row - offset))
        } else {
            let drive = row - offset - entries;
            (drive < self.drives.borrow().len()).then_some(Slot::Drive(drive))
        }
    }
    /// The first entry row met going from `from` toward `to`, both included.
    pub fn entry_toward(&self, from: usize, to: usize) -> Option<usize> {
        let rows: Box<dyn Iterator<Item = usize>> = if from <= to {
            Box::new(from..=to)
        } else {
            Box::new((to..=from).rev())
        };
        rows.into_iter()
            .find(|&row| matches!(self.slot(row), Some(Slot::Entry(_))))
    }
    /// Starting a range from "..", a drive or a comparison gap uses the first
    /// entry in the direction of travel, independent of the previous selection.
    pub fn leave_special(&self, row: usize, extend: bool) {
        if let Some(special) = self.special.take()
            && extend
            && let Some(first) = self.entry_toward(self.special_row(special), row)
            && let Some(Slot::Entry(index)) = self.slot(first)
        {
            self.selection.borrow_mut().anchor = Some(index);
        }
    }
    pub fn special_row(&self, special: Special) -> usize {
        let data = self.data.borrow();
        match special {
            Special::Parent => 0,
            Special::Drive(i) => data.offset() + data.rows.len() + i,
            Special::Gap(row) => row,
        }
    }
    /// Global row of entry `index`.
    pub fn entry_row(&self, index: usize) -> usize {
        match &*self.compare.borrow() {
            Some((aligned, side)) => aligned.row_of(*side, index).unwrap_or(0),
            None => index + self.data.borrow().offset(),
        }
    }
    pub fn on_parent(&self) -> bool {
        self.special.get() == Some(Special::Parent)
    }
}
thread_local! {
    /// Slint images made from icon pixels, once per icon key (UI thread only).
    static IMAGES: RefCell<HashMap<icons::Key, slint::Image>> = RefCell::new(HashMap::new());
}
/// The shared image for a type or drive icon.
pub(super) fn icon_image(key: &icons::Key) -> slint::Image {
    IMAGES.with(|images| {
        let mut images = images.borrow_mut();
        if let Some(image) = images.get(key) {
            return image.clone();
        }
        if let Some(pixels) = icons::get(key) {
            let image = slint::Image::from_rgba8(pixels);
            images.insert(key.clone(), image.clone());
            return image;
        }
        slint::Image::default()
    })
}
impl RowsModel {
    /// Keep displayed images alive independently of eviction from the worker cache.
    pub fn page_icons(&self) -> Vec<icons::Key> {
        let data = self.data.borrow();
        let start = self.page_start.get();
        let files: Vec<_> = (start..start + self.row_count())
            .filter_map(|row| match self.slot(row)? {
                Slot::Entry(i) => data.rows.get(i),
                _ => None,
            })
            .filter(|entry| entry.icon.is_path())
            .collect();
        let keys: HashSet<_> = files.iter().map(|entry| &entry.icon).collect();
        let mut images = self.file_images.borrow_mut();
        images.retain(|key, _| keys.contains(key));
        files
            .into_iter()
            .filter(|entry| !images.contains_key(&entry.icon) && icons::needs_lookup(&entry.icon))
            .map(|entry| entry.icon.clone())
            .collect()
    }

    fn entry_icon(&self, entry: &Entry) -> slint::Image {
        if entry.icon.is_path() {
            let mut images = self.file_images.borrow_mut();
            if let Some(image) = images.get(&entry.icon) {
                return image.clone();
            }
            if let Some(pixels) = icons::get(&entry.icon) {
                let image = slint::Image::from_rgba8(pixels);
                images.insert(entry.icon.clone(), image.clone());
                return image;
            }
        }
        icon_image(&entry.type_icon)
    }

    /// All rows: "..", entries, drives.
    pub fn total(&self) -> usize {
        if let Some((aligned, _)) = &*self.compare.borrow() {
            return aligned.pairs.len();
        }
        let data = self.data.borrow();
        data.rows.len() + data.offset() + self.drives.borrow().len()
    }
    /// Shows the page holding global row `row`; true if the page changed.
    pub fn show_page_of(&self, row: usize) -> bool {
        let size = self.page_size.get().max(1);
        let start = row.min(self.total().saturating_sub(1)) / size * size;
        let changed = start != self.page_start.get();
        self.page_start.set(start);
        changed
    }
    pub fn pages(&self) -> (usize, usize) {
        let size = self.page_size.get().max(1);
        (
            self.page_start.get() / size + 1,
            self.total().div_ceil(size).max(1),
        )
    }
    /// The shown page's widest name (with its search location) and kind, guessed by
    /// character count with wide characters counting double. The pane measures these two
    /// to widen the kind column into room the names leave.
    pub fn widest(&self) -> (String, String) {
        let guess = |s: &str| {
            s.chars()
                .map(|c| if c.len_utf8() > 2 { 2 } else { 1 })
                .sum::<usize>()
        };
        let (mut name, mut kind) = (String::new(), String::new());
        let start = self.page_start.get();
        let data = self.data.borrow();
        for row in start..start + self.row_count() {
            let (location, stem, type_name) = match self.slot(row) {
                Some(Slot::Entry(i)) => {
                    let Some(entry) = data.rows.get(i) else {
                        continue;
                    };
                    (
                        display_location(entry),
                        entry.stem.as_ref(),
                        entry.type_name.as_ref(),
                    )
                }
                Some(Slot::Parent) => (String::new(), "..", ""),
                _ => continue,
            };
            let [location, stem] = [location.as_str(), stem].map(listing::visible);
            let shown = format!("{location}{stem}");
            if guess(&shown) > guess(&name) {
                name = shown;
            }
            if guess(type_name) > guess(&kind) {
                kind = type_name.to_owned();
            }
        }
        (name, kind)
    }
}
impl Model for RowsModel {
    type Data = Row;
    fn row_count(&self) -> usize {
        self.total()
            .saturating_sub(self.page_start.get())
            .min(self.page_size.get().max(1))
    }
    fn row_data(&self, row: usize) -> Option<Row> {
        if row >= self.row_count() {
            return None;
        }
        self.row_at(self.page_start.get() + row)
    }
    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}
impl RowsModel {
    /// Row `row` of the whole list.
    pub fn row_at(&self, row: usize) -> Option<Row> {
        let index = match self.slot(row)? {
            Slot::Parent => {
                let folder = icons::type_key("", true);
                return Some(Row {
                    name: "..".into(),
                    size: "[DIR]".into(),
                    directory: true,
                    parent: true,
                    current: self.on_parent(),
                    icon: icon_image(&folder),
                    ..Row::default()
                });
            }
            Slot::Drive(i) => {
                let drives = self.drives.borrow();
                let drive = &drives[i];
                return Some(Row {
                    name: listing::visible(&drive.name).as_ref().into(),
                    // No medium (empty optical drive): no bar, no free space.
                    kind: if drive.total > 0 {
                        format!("{} フリー", listing::format_size(drive.free))
                    } else {
                        String::new()
                    }
                    .into(),
                    drive: true,
                    used: if drive.total > 0 {
                        1.0 - drive.free as f32 / drive.total as f32
                    } else {
                        0.0
                    },
                    current: self.special.get() == Some(Special::Drive(i)),
                    icon: icon_image(&drive.icon),
                    ..Row::default()
                });
            }
            Slot::Gap => {
                return Some(Row {
                    compare: true,
                    gap: true,
                    current: self.special.get() == Some(Special::Gap(row)),
                    ..Row::default()
                });
            }
            Slot::Entry(index) => index,
        };
        let diff = self
            .compare
            .borrow()
            .as_ref()
            .map(|(aligned, _)| aligned.diffs[row]);
        let data = self.data.borrow();
        let entry = data.rows.get(index)?;
        let selection = self.selection.borrow();
        let (date, time) = listing::format_date(entry.modified, jiff::ZonedDateTime::now().date());
        let tint = (!entry.directory)
            .then(|| {
                self.ext_colors
                    .borrow()
                    .get(&entry.ext.to_lowercase())
                    .copied()
            })
            .flatten();
        let display_location = display_location(entry);
        let [location, name, ext] =
            [&display_location, &entry.stem, &entry.ext].map(|s| listing::visible(s));
        let spoof = [&location, &name, &ext]
            .iter()
            .any(|s| matches!(s, Cow::Owned(_)));
        Some(Row {
            icon: self.entry_icon(entry),
            transfer: self.clipboard.borrow().state(&entry.path),
            hidden: entry.hidden(),
            readonly: entry.attributes & 0x1 != 0,
            tinted: tint.is_some(),
            tint: tint.unwrap_or_default(),
            location: location.as_ref().into(),
            name: name.as_ref().into(),
            ext: ext.as_ref().into(),
            spoof,
            size: if entry.directory {
                "[DIR]".into()
            } else {
                listing::format_size(entry.size).into()
            },
            date: date.into(),
            time: time.into(),
            attr: listing::format_attributes(entry.attributes).into(),
            kind: entry.type_name.as_ref().into(),
            directory: entry.directory,
            selected: selection.contains(&entry.path),
            current: self.special.get().is_none() && selection.current == Some(index),
            compare: diff.is_some(),
            duplicate_mark: self
                .duplicates
                .borrow()
                .as_ref()
                .filter(|scan| scan.matches(&data, self.compare.borrow().as_ref().map(|(a, _)| a)))
                .map_or("", |scan| scan.mark(index, entry))
                .into(),
            diff: diff.map_or(0, |d| d.kind),
            diff_pending: diff.is_some_and(|d| d.pending),
            diff_unreadable: diff.is_some_and(|d| d.unreadable),
            size_diff: diff.is_some_and(|d| d.size),
            time_diff: diff.is_some_and(|d| d.time),
            attr_diff: diff.is_some_and(|d| d.attr),
            ..Row::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_icon_uses_the_type_icon_before_and_after_lookup() {
        let _ole = crate::shell::Apartment::new().unwrap();
        let model = RowsModel {
            clipboard: Default::default(),
            compare: Default::default(),
            duplicates: Default::default(),
            data: Default::default(),
            selection: Default::default(),
            drives: Default::default(),
            special: Default::default(),
            page_start: Default::default(),
            page_size: Default::default(),
            ext_colors: Default::default(),
            notify: Default::default(),
            file_images: Default::default(),
        };
        let dir = std::env::temp_dir();
        let name = format!("enyfile-missing-icon-{}.exe", std::process::id());
        let entry = listing::entry(
            &dir,
            listing::Raw {
                name: name.into(),
                size: 0,
                modified: std::time::UNIX_EPOCH,
                attributes: 0,
                directory: false,
            },
        );
        assert_ne!(entry.icon, entry.type_icon);
        assert!(icons::needs_lookup(&entry.icon));
        let expected = icon_image(&entry.type_icon).to_rgba8().unwrap();
        let check_fallback = || {
            let actual = model.entry_icon(&entry).to_rgba8().unwrap();
            assert_eq!(actual.as_bytes(), expected.as_bytes());
            assert!(model.file_images.borrow().is_empty());
        };
        check_fallback();
        assert!(!icons::ensure_path(&entry.icon, &entry.path));
        assert!(!icons::needs_lookup(&entry.icon));
        check_fallback();
    }
}
