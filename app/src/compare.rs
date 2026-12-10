//! Ctrl+Shift+D: two folders side by side, with a metadata check of matched folders.
//! The old side is the left / upper pane.
use crate::listing::{self, Entry};
use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{HashMap, HashSet},
    ffi::OsStr,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering as AtomicOrdering},
    },
    time::Duration,
};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

const FILE_DIFF_ATTRIBUTES: u32 = 0x27;
#[derive(Clone, Copy)]
pub enum FolderState {
    Pending,
    Checked(FolderResult),
}

pub type FolderStates = HashMap<Arc<PathBuf>, FolderState>;

trait ComparisonName {
    fn native_name(&self) -> &OsStr;
    fn folded_name(&self) -> Cow<'_, str>;
    fn is_directory(&self) -> bool;
}

impl ComparisonName for Entry {
    fn native_name(&self) -> &OsStr {
        self.path.file_name().expect("listing entry has a name")
    }

    fn folded_name(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.name_fold)
    }

    fn is_directory(&self) -> bool {
        self.directory
    }
}

impl ComparisonName for listing::Raw {
    fn native_name(&self) -> &OsStr {
        &self.name
    }

    fn folded_name(&self) -> Cow<'_, str> {
        Cow::Owned(self.name.to_string_lossy().to_lowercase())
    }

    fn is_directory(&self) -> bool {
        self.directory
    }
}

/// For each left item, its right partner, followed by the right-side usage flags.
fn match_names<T: ComparisonName>(old: &[T], new: &[T]) -> (Vec<Option<usize>>, Vec<bool>) {
    let mut partners = vec![None; old.len()];
    let mut taken = vec![false; new.len()];
    // Reserve exact matches before a case-insensitive match can claim them.
    let mut exact = HashMap::with_capacity(new.len());
    for (j, entry) in new.iter().enumerate() {
        exact.insert((entry.is_directory(), entry.native_name()), j);
    }
    for (i, entry) in old.iter().enumerate() {
        if let Some(j) = exact.remove(&(entry.is_directory(), entry.native_name())) {
            partners[i] = Some(j);
            taken[j] = true;
        }
    }
    if exact.is_empty() || partners.iter().all(Option::is_some) {
        return (partners, taken);
    }

    let mut folded: HashMap<_, Vec<_>> = HashMap::new();
    for ((directory, _), j) in exact {
        folded
            .entry((directory, new[j].folded_name()))
            .or_default()
            .push(j);
    }
    // Resolve folded collisions in native name order, independently of enumeration
    // order or the natural sort used by the display. Pop the smallest right name.
    for candidates in folded.values_mut() {
        candidates.sort_unstable_by(|&a, &b| new[b].native_name().cmp(new[a].native_name()));
    }
    let mut unmatched: Vec<_> = (0..old.len()).filter(|&i| partners[i].is_none()).collect();
    unmatched.sort_unstable_by(|&a, &b| old[a].native_name().cmp(old[b].native_name()));
    for i in unmatched {
        let entry = &old[i];
        if let Some(j) = folded
            .get_mut(&(entry.is_directory(), entry.folded_name()))
            .and_then(Vec::pop)
        {
            partners[i] = Some(j);
            taken[j] = true;
        }
    }
    (partners, taken)
}

/// Matches names independently of display order, then merges the two name-sorted listings.
/// Indexes refer to the base listings.
pub fn match_rows(old: &[Entry], new: &[Entry]) -> Vec<[Option<usize>; 2]> {
    let (partners, taken) = match_names(old, new);
    let pairs = partners.into_iter().enumerate().map(|(i, j)| [Some(i), j]);
    let right_only_count = taken.iter().filter(|&&taken| !taken).count();
    if right_only_count == 0 {
        return pairs.collect();
    }
    let mut right_only = taken
        .into_iter()
        .enumerate()
        .filter_map(|(j, taken)| (!taken).then_some(j))
        .peekable();
    let mut display = Vec::with_capacity(old.len() + right_only_count);
    for (i, pair) in pairs.enumerate() {
        // The left entry supplies the display key for a paired row.
        while let Some(j) =
            right_only.next_if(|&j| listing::name_order(&old[i], &new[j]) == Ordering::Greater)
        {
            display.push([None, Some(j)]);
        }
        display.push(pair);
    }
    display.extend(right_only.map(|j| [None, Some(j)]));
    display
}

/// Only matched, ordinary folders get a child listing.
pub fn folder_pairs(base: [&[Entry]; 2], pairs: &[[Option<usize>; 2]]) -> Vec<[Arc<PathBuf>; 2]> {
    pairs
        .iter()
        .filter_map(|&[a, b]| {
            let (a, b) = (&base[0][a?], &base[1][b?]);
            (a.directory
                && a.path != b.path
                && (a.attributes | b.attributes) & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0)
                .then(|| [a.path.clone(), b.path.clone()])
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FolderResult {
    pub changed: bool,
    pub unreadable: bool,
}

pub fn compare_children(
    old: &Path,
    new: &Path,
    show_hidden: [bool; 2],
    stop: &AtomicBool,
) -> Option<FolderResult> {
    let reparse = FILE_ATTRIBUTE_REPARSE_POINT.0;
    let attributes = |dir: &Path| std::fs::symlink_metadata(dir).map(|m| m.file_attributes());
    let children =
        |dir: &Path, show_hidden| listing::scan_folder(dir, show_hidden, true, stop).transpose();
    let mut result = FolderResult::default();
    let mut pending = vec![(old.to_path_buf(), new.to_path_buf())];
    while let Some((old, new)) = pending.pop() {
        if stop.load(AtomicOrdering::Relaxed) {
            return None;
        }
        // A folder may have been replaced by a link after it was listed.
        let (a, b) = (attributes(&old), attributes(&new));
        let ordinary = |attr| attr & reparse == 0;
        if !a.is_ok_and(ordinary) || !b.is_ok_and(ordinary) {
            result.unreadable = true;
        } else if let (Ok(a), Ok(b)) = (
            children(&old, show_hidden[0])?,
            children(&new, show_hidden[1])?,
        ) {
            result.changed = compare_child_rows(&old, &new, &a.rows, &b.rows, &mut pending);
        } else {
            result.unreadable = true;
        }
        if result.changed {
            break;
        }
    }
    (!stop.load(AtomicOrdering::Relaxed)).then_some(result)
}

/// Returns true as soon as a difference is known, leaving queued descendants unvisited.
fn compare_child_rows(
    old: &Path,
    new: &Path,
    a: &[listing::Raw],
    b: &[listing::Raw],
    pending: &mut Vec<(PathBuf, PathBuf)>,
) -> bool {
    if a.len() != b.len() {
        return true;
    }
    let (partners, _) = match_names(a, b);
    let reparse = FILE_ATTRIBUTE_REPARSE_POINT.0;
    for (a, j) in a.iter().zip(partners) {
        let Some(j) = j else { return true };
        let b = &b[j];
        if reparse_differs(a.attributes, b.attributes)
            || (!a.directory
                && (a.size != b.size
                    || time_differs(a.modified, b.modified)
                    || (a.attributes ^ b.attributes) & FILE_DIFF_ATTRIBUTES != 0))
        {
            return true;
        }
        if a.directory && (a.attributes | b.attributes) & reparse == 0 {
            pending.push((old.join(&a.name), new.join(&b.name)));
        }
    }
    false
}

/// How one row differs. `kind`: 0 same, 1 only on the new side ("+"), 2 only on the old
/// side ("-"), 3 on both sides but different (the differing cells are flagged).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Diff {
    pub kind: i32,
    pub pending: bool,
    pub unreadable: bool,
    pub size: bool,
    pub time: bool,
    pub attr: bool,
}
/// The rows both panes show: for each row the entry of each side, if any.
#[derive(Debug, Default)]
pub struct Aligned {
    pub pairs: std::rc::Rc<Vec<[Option<usize>; 2]>>,
    pub diffs: Vec<Diff>,
    /// Entry index -> row, per side.
    pub rows: [Vec<usize>; 2],
    /// Rows only on the old side, only on the new side, differing, the same.
    pub counts: [usize; 4],
    pub pending: usize,
    pub unreadable: usize,
}
impl Aligned {
    pub fn row_of(&self, side: usize, entry: usize) -> Option<usize> {
        self.rows[side].get(entry).copied()
    }
}

/// Projects the base row matches onto the visible rows, leaving out equal rows in difference mode.
pub fn align<'a>(
    base: [&'a [Entry]; 2],
    pairs: &[[Option<usize>; 2]],
    only_diff: bool,
    folders: &FolderStates,
    incomplete: [bool; 2],
) -> (Aligned, [Vec<&'a Entry>; 2]) {
    let mut aligned = Aligned::default();
    let visible_pairs = std::rc::Rc::make_mut(&mut aligned.pairs);
    let mut shown = [Vec::new(), Vec::new()];
    // A same-name file and folder are displayed as distinct rows, but each is known to exist.
    let names: [_; 2] = std::array::from_fn(|side| {
        incomplete[side].then(|| {
            base[side]
                .iter()
                .map(|entry| entry.name_fold.as_str())
                .collect::<HashSet<_>>()
        })
    });
    let unmatched = |side: usize, entry: &Entry, kind| {
        if names[side]
            .as_ref()
            .is_some_and(|names| !names.contains(entry.name_fold.as_str()))
        {
            Diff {
                unreadable: true,
                ..Diff::default()
            }
        } else {
            Diff {
                kind,
                ..Diff::default()
            }
        }
    };
    for &[a, b] in pairs {
        let pair = [a.map(|i| &base[0][i]), b.map(|i| &base[1][i])];
        let diff = match pair {
            [Some(a), Some(b)] => {
                let mut diff = differ(a, b);
                match folders.get(&a.path) {
                    Some(FolderState::Pending) => diff.pending = true,
                    Some(FolderState::Checked(result)) => {
                        diff.unreadable = result.unreadable;
                        if result.changed {
                            diff.kind = 3;
                        }
                    }
                    None => {}
                }
                diff
            }
            [Some(a), None] => unmatched(1, a, 2),
            [None, Some(b)] => unmatched(0, b, 1),
            [None, None] => unreachable!("every match contains at least one entry"),
        };
        let count = match diff.kind {
            2 => 0,
            1 => 1,
            3 => 2,
            _ => 3,
        };
        if diff.pending {
            aligned.pending += 1;
        } else if !diff.unreadable || diff.kind != 0 {
            aligned.counts[count] += 1;
        }
        if diff.unreadable {
            aligned.unreadable += 1;
        }
        if only_diff && diff.kind == 0 && !diff.pending && !diff.unreadable {
            continue;
        }
        let row = visible_pairs.len();
        let mut indexes = [None, None];
        for side in 0..2 {
            if let Some(entry) = pair[side] {
                indexes[side] = Some(shown[side].len());
                aligned.rows[side].push(row);
                shown[side].push(entry);
            }
        }
        visible_pairs.push(indexes);
        aligned.diffs.push(diff);
    }
    (aligned, shown)
}

/// File size, modified time (FAT keeps even seconds), and A R H S attributes.
/// Matched folders are classified by their contents check.
fn differ(a: &Entry, b: &Entry) -> Diff {
    let reparse = reparse_differs(a.attributes, b.attributes);
    if a.directory {
        return Diff {
            kind: if reparse { 3 } else { 0 },
            ..Diff::default()
        };
    }
    let size = a.size != b.size;
    let time = time_differs(a.modified, b.modified);
    let attr = (a.attributes ^ b.attributes) & FILE_DIFF_ATTRIBUTES != 0;
    Diff {
        kind: if size || time || attr || reparse {
            3
        } else {
            0
        },
        size,
        time,
        attr,
        pending: false,
        unreadable: false,
    }
}

fn reparse_differs(a: u32, b: u32) -> bool {
    (a ^ b) & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

fn time_differs(a: std::time::SystemTime, b: std::time::SystemTime) -> bool {
    a.duration_since(b).unwrap_or_else(|e| e.duration()) > Duration::from_secs(2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{path::PathBuf, sync::Arc, time::UNIX_EPOCH};
    fn align<'a>(
        old: &'a [Entry],
        new: &'a [Entry],
        only_diff: bool,
    ) -> (Aligned, [Vec<&'a Entry>; 2]) {
        align_with_folders(old, new, only_diff, &FolderStates::new())
    }

    fn align_with_folders<'a>(
        old: &'a [Entry],
        new: &'a [Entry],
        only_diff: bool,
        folders: &FolderStates,
    ) -> (Aligned, [Vec<&'a Entry>; 2]) {
        super::align(
            [old, new],
            &match_rows(old, new),
            only_diff,
            folders,
            [false; 2],
        )
    }

    fn folder_pairs(old: &[Entry], new: &[Entry]) -> Vec<[Arc<PathBuf>; 2]> {
        super::folder_pairs([old, new], &match_rows(old, new))
    }

    fn entry(name: &str, directory: bool, size: u64, secs: u64) -> Entry {
        Entry {
            path: Arc::new(PathBuf::from(name)),
            name: name.into(),
            name_fold: name.to_lowercase(),
            location: String::new(),
            stem: name.into(),
            ext: String::new(),
            size,
            modified: UNIX_EPOCH + Duration::from_secs(secs),
            attributes: 0x20,
            type_name: "".into(),
            directory,
            wide_name: crate::listing::WideName::new(name.encode_utf16()),
            type_icon: crate::icons::type_key("", directory),
            icon: crate::icons::type_key("", directory),
        }
    }
    fn folder_changes(
        old: &[Entry],
        new: &[Entry],
        show_hidden: [bool; 2],
        stop: &AtomicBool,
    ) -> FolderStates {
        folder_pairs(old, new)
            .into_iter()
            .filter_map(|[a, b]| {
                let result = compare_children(&a, &b, show_hidden, stop)?;
                (result != FolderResult::default()).then_some((a, FolderState::Checked(result)))
            })
            .collect()
    }

    #[test]
    fn incomplete_listings_keep_unknown_rows_in_difference_mode() {
        let old = [
            entry("type", true, 0, 0),
            entry("changed", false, 1, 0),
            entry("old-only", false, 1, 0),
            entry("same", false, 1, 0),
        ];
        let new = [
            entry("changed", false, 2, 0),
            entry("new-only", false, 1, 0),
            entry("same", false, 1, 0),
            entry("type", false, 1, 0),
        ];
        let pairs = match_rows(&old, &new);
        for (incomplete, counts, expected_unknown) in [
            ([true, false], [2, 1, 1, 1], vec!["new-only"]),
            ([false, true], [1, 2, 1, 1], vec!["old-only"]),
            ([true, true], [1, 1, 1, 1], vec!["new-only", "old-only"]),
            ([false, false], [2, 2, 1, 1], vec![]),
        ] {
            let (aligned, shown) =
                super::align([&old, &new], &pairs, true, &FolderStates::new(), incomplete);
            assert_eq!(aligned.counts, counts);
            assert_eq!(aligned.diffs.len(), 5);
            assert!(aligned.diffs.iter().any(|diff| diff.kind == 3 && diff.size));
            let unknown: Vec<_> = aligned
                .pairs
                .iter()
                .zip(&aligned.diffs)
                .filter(|(_, diff)| diff.unreadable)
                .map(|([a, b], diff)| {
                    assert_eq!(diff.kind, 0);
                    a.map(|i| shown[0][i].name.as_str())
                        .or_else(|| b.map(|i| shown[1][i].name.as_str()))
                        .unwrap()
                })
                .collect();
            assert_eq!(unknown, expected_unknown);
            assert_eq!(aligned.unreadable, unknown.len());
        }
    }

    #[test]
    fn pending_folders_stay_visible_until_resolved() {
        let mut old = [entry("folder", true, 0, 0)];
        let new = [entry("folder", true, 0, 0)];
        old[0].path = Arc::new(PathBuf::from("old/folder"));
        let base = [old.as_slice(), new.as_slice()];
        let pairs = match_rows(base[0], base[1]);
        let [[a, _]]: [[Arc<PathBuf>; 2]; 1] =
            super::folder_pairs(base, &pairs).try_into().unwrap();
        let mut states = FolderStates::from([(a.clone(), FolderState::Pending)]);
        let (aligned, _) = super::align(base, &pairs, true, &states, [false; 2]);
        assert!(aligned.diffs[0].pending);
        assert_eq!(aligned.pending, 1);
        assert_eq!(aligned.counts, [0; 4]);
        states.remove(&a);
        let (aligned, _) = super::align(base, &pairs, true, &states, [false; 2]);
        assert!(aligned.pairs.is_empty());
        assert_eq!(aligned.counts, [0, 0, 0, 1]);
    }

    #[test]
    fn folder_diff_checks_nested_metadata_and_skips_reparse_points() {
        let root = std::env::temp_dir().join(format!("enyfile-folder-diff-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = Cleanup(root);
        let a = root.0.join("old");
        let b = root.0.join("new");
        std::fs::create_dir_all(a.join("sub")).unwrap();
        std::fs::create_dir_all(b.join("sub")).unwrap();
        let mut old = [entry("folder", true, 0, 0)];
        let mut new = [entry("folder", true, 0, 0)];
        old[0].path = Arc::new(a.clone());
        new[0].path = Arc::new(b.clone());
        let stop = AtomicBool::new(false);
        assert!(folder_changes(&old, &new, [false; 2], &stop).is_empty());
        let cancelled = AtomicBool::new(true);
        assert!(compare_children(&a, &b, [false; 2], &cancelled).is_none());

        let direct = a.join("direct.txt");
        std::fs::write(&direct, b"only on the old side").unwrap();
        let folders = folder_changes(&old, &new, [false; 2], &stop);
        let (aligned, _) = align_with_folders(&old, &new, true, &folders);
        assert_eq!(aligned.diffs[0].kind, 3);
        std::fs::remove_file(direct).unwrap();

        std::fs::write(a.join("sub/file.txt"), b"old").unwrap();
        std::fs::write(b.join("sub/FILE.TXT"), b"longer").unwrap();
        let folders = folder_changes(&old, &new, [false; 2], &stop);
        let (aligned, _) = align_with_folders(&old, &new, true, &folders);
        assert_eq!(aligned.counts, [0, 0, 1, 0]);
        assert_eq!(aligned.diffs[0].kind, 3);

        // The right root was listed as an ordinary folder, then replaced before the walk.
        std::fs::remove_file(b.join("sub/FILE.TXT")).unwrap();
        std::fs::remove_dir(b.join("sub")).unwrap();
        std::fs::remove_dir(&b).unwrap();
        let target = root.0.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("only-in-link-target.txt"), b"target").unwrap();
        let junction = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&b)
            .arg(&target)
            .output()
            .unwrap();
        assert!(junction.status.success(), "{junction:?}");
        let result = compare_children(&a, &b, [false; 2], &stop).unwrap();
        assert_eq!(
            result,
            FolderResult {
                unreadable: true,
                changed: false
            }
        );
        let folders = folder_changes(&old, &new, [false; 2], &stop);
        let (aligned, _) = align_with_folders(&old, &new, true, &folders);
        assert_eq!(aligned.diffs.len(), 1);
        assert!(aligned.diffs[0].unreadable);

        new[0].attributes |= FILE_ATTRIBUTE_REPARSE_POINT.0;
        assert!(folder_changes(&old, &new, [false; 2], &stop).is_empty());
    }

    #[test]
    fn junction_difference_is_visible_at_both_depths() {
        let root =
            std::env::temp_dir().join(format!("enyfile-compare-junction-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = Cleanup(root);
        let old = root.0.join("old");
        let new = root.0.join("new");
        let target = root.0.join("target");
        std::fs::create_dir(&target).unwrap();
        for parent in [&old, &new] {
            std::fs::create_dir_all(parent.join("nested")).unwrap();
            std::fs::create_dir(parent.join("same")).unwrap();
        }
        for (old_parent, new_parent) in [
            (old.clone(), new.clone()),
            (old.join("nested"), new.join("nested")),
        ] {
            std::fs::create_dir(old_parent.join("item")).unwrap();
            let status = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(new_parent.join("item"))
                .arg(&target)
                .output()
                .unwrap();
            assert!(status.status.success(), "{status:?}");
        }
        let load = |parent: &Path| {
            ["item", "nested", "same"]
                .into_iter()
                .map(|name| {
                    let path = parent.join(name);
                    let mut row = entry(name, true, 0, 0);
                    row.attributes = std::fs::symlink_metadata(&path).unwrap().file_attributes();
                    row.path = Arc::new(path);
                    row
                })
                .collect::<Vec<_>>()
        };
        let old = load(&old);
        let new = load(&new);
        assert_eq!(
            folder_pairs(&old, &new),
            vec![
                [old[1].path.clone(), new[1].path.clone()],
                [old[2].path.clone(), new[2].path.clone()]
            ]
        );
        let folders = folder_changes(&old, &new, [false; 2], &AtomicBool::new(false));
        for only_diff in [false, true] {
            let (aligned, shown) = align_with_folders(&old, &new, only_diff, &folders);
            assert_eq!(aligned.counts, [0, 0, 2, 1]);
            assert_eq!(aligned.unreadable, 0);
            let kinds = if only_diff { vec![3, 3] } else { vec![3, 3, 0] };
            assert_eq!(
                aligned
                    .diffs
                    .iter()
                    .map(|diff| diff.kind)
                    .collect::<Vec<_>>(),
                kinds
            );
            for side in shown {
                assert_eq!(
                    side.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
                    if only_diff {
                        vec!["item", "nested"]
                    } else {
                        vec!["item", "nested", "same"]
                    }
                );
            }
        }
    }

    #[test]
    fn hidden_items_follow_each_pane_at_every_depth() {
        use std::os::windows::ffi::OsStrExt as _;
        use windows::{
            Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW},
            core::PCWSTR,
        };

        let _ole = crate::shell::Apartment::new().unwrap();
        let root =
            std::env::temp_dir().join(format!("enyfile-hidden-compare-{}", std::process::id()));
        let dirs = [root.join("old"), root.join("new")];
        for (dir, name) in dirs.iter().zip(["old.txt", "new.txt"]) {
            std::fs::create_dir_all(dir.join("child").join("nested")).unwrap();
            for parent in [dir.clone(), dir.join("child").join("nested")] {
                let path = parent.join(name);
                std::fs::write(&path, b"hidden").unwrap();
                let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
                // SAFETY: wide holds the NUL-terminated path for the duration of the call.
                unsafe {
                    SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_HIDDEN).unwrap();
                }
            }
        }
        let stop = AtomicBool::new(false);
        for old_hidden in [false, true] {
            for new_hidden in [false, true] {
                let flags = [old_hidden, new_hidden];
                let rows = std::array::from_fn::<_, 2, _>(|side| {
                    let (_, mut rows, incomplete) =
                        listing::read(&dirs[side], flags[side], || {}).unwrap();
                    assert!(!incomplete);
                    rows.sort_by(listing::name_order);
                    rows
                });
                let (direct, _) = align(&rows[0], &rows[1], true);
                assert_eq!(
                    &direct.counts[..2],
                    &[old_hidden as usize, new_hidden as usize]
                );
                assert_eq!(direct.unreadable, 0);

                let folders = folder_changes(&rows[0], &rows[1], flags, &stop);
                let (recursive, _) = align_with_folders(&rows[0], &rows[1], true, &folders);
                assert_eq!(recursive.counts[2], usize::from(old_hidden || new_hidden));
                assert_eq!(recursive.unreadable, 0);
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unreadable_folders_stay_visible_and_known_differences_stop_the_walk() {
        let root =
            std::env::temp_dir().join(format!("enyfile-folder-unreadable-{}", std::process::id()));
        let a = root.join("old");
        let b = root.join("new");
        std::fs::create_dir_all(&a).unwrap();
        let mut old = [entry("folder", true, 0, 0)];
        let mut new = [entry("folder", true, 0, 0)];
        old[0].path = Arc::new(a.clone());
        new[0].path = Arc::new(b.clone());
        let stop = AtomicBool::new(false);
        let folders = folder_changes(&old, &new, [false; 2], &stop);
        let (aligned, _) = align_with_folders(&old, &new, true, &folders);
        assert_eq!(aligned.counts, [0; 4]);
        assert_eq!(aligned.unreadable, 1);
        assert_eq!(aligned.diffs[0].kind, 0);
        assert!(aligned.diffs[0].unreadable);

        // The roots are still readable. Opening the matched child itself fails on one side.
        std::fs::create_dir_all(a.join("sub")).unwrap();
        std::fs::create_dir_all(b.join("sub")).unwrap();
        std::fs::write(a.join("added.txt"), "").unwrap();
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(b.join("sub"))
            .unwrap();
        let folders = folder_changes(&old, &new, [false; 2], &stop);
        let (aligned, _) = align_with_folders(&old, &new, true, &folders);
        assert_eq!(aligned.counts, [0, 0, 1, 0]);
        assert_eq!(aligned.unreadable, 0);
        assert_eq!(aligned.diffs[0].kind, 3);
        assert!(!aligned.diffs[0].unreadable);
        drop(held);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rows_line_up_by_name() {
        let old = [
            entry("docs", true, 0, 0),
            entry("a.txt", false, 1, 100),
            entry("b.txt", false, 5, 100),
            entry("file2", false, 1, 100),
        ];
        let new = [
            entry("lib", true, 0, 0),
            entry("A.TXT", false, 1, 101),
            entry("b.txt", false, 6, 100),
            entry("file10", false, 1, 100),
        ];
        let (aligned, shown) = align(&old, &new, false);
        let names = |side: usize| -> Vec<String> {
            aligned
                .pairs
                .iter()
                .map(|p| p[side].map_or("".into(), |i| shown[side][i].name.clone()))
                .collect()
        };
        assert_eq!(names(0), ["docs", "", "a.txt", "b.txt", "file2", ""]);
        assert_eq!(names(1), ["", "lib", "A.TXT", "b.txt", "", "file10"]);
        let kinds: Vec<i32> = aligned.diffs.iter().map(|d| d.kind).collect();
        assert_eq!(
            kinds,
            [2, 1, 0, 3, 2, 1],
            "a.txt: 1 s apart and a different case are the same"
        );
        assert_eq!(
            aligned.diffs[3],
            Diff {
                kind: 3,
                pending: false,
                unreadable: false,
                size: true,
                time: false,
                attr: false
            }
        );
        assert_eq!(aligned.counts, [2, 2, 1, 1]);
        assert_eq!(
            aligned.row_of(1, 1),
            Some(2),
            "A.TXT is the second entry shown on the right, row 2"
        );
        let (only, shown) = align(&old, &new, true);
        assert_eq!(only.pairs.len(), 5);
        assert!(shown[0].iter().all(|e| e.name != "a.txt"));
    }
    #[test]
    fn natural_order_ties_do_not_hide_exact_matches_or_distinct_names() {
        let composed = "é.txt";
        let decomposed = "e\u{301}.txt";
        let old = [entry(composed, false, 1, 0)];
        let mut new = [entry(composed, false, 1, 0), entry(decomposed, false, 1, 0)];
        assert_eq!(listing::name_order(&new[0], &new[1]), Ordering::Equal);
        listing::sort(&mut new, 0, false);
        assert_eq!(new[0].name, decomposed);
        let (all, shown) = align(&old, &new, false);
        assert_eq!(all.counts, [0, 1, 0, 1]);
        assert_eq!(all.pairs.as_slice(), [[Some(0), Some(0)], [None, Some(1)]]);
        assert_eq!(shown[1][0].name, composed);
        assert_eq!(shown[1][1].name, decomposed);
        let (only, shown) = align(&old, &new, true);
        assert_eq!(only.pairs.as_slice(), [[None, Some(0)]]);
        assert_eq!(shown[1][0].name, decomposed);

        let (distinct, _) = align(&old, &new[..1], true);
        assert_eq!(distinct.counts, [1, 1, 0, 0]);
    }

    #[test]
    fn case_collisions_reserve_exact_matches_and_pair_each_remaining_item_once() {
        let old = [
            entry("CASE.txt", false, 1, 0),
            entry("Case.txt", false, 2, 0),
            entry("cASE.txt", false, 3, 0),
        ];
        let new = [
            entry("Case.txt", false, 2, 0),
            entry("case.txt", false, 1, 0),
        ];
        assert_eq!(
            match_rows(&old, &new),
            [[Some(0), Some(1)], [Some(1), Some(0)], [Some(2), None]]
        );
        let (all, shown) = align(&old, &new, false);
        assert_eq!(all.counts, [1, 0, 0, 2]);
        assert_eq!(shown.each_ref().map(Vec::len), [3, 2]);
        let (only, shown) = align(&old, &new, true);
        assert_eq!(only.pairs.as_slice(), [[Some(0), None]]);
        assert_eq!(shown[0][0].name, "cASE.txt");
    }

    #[test]
    fn case_collisions_have_the_same_differences_at_both_depths() {
        let old = [
            entry("CASE.txt", false, 1, 0),
            entry("Case.txt", false, 2, 0),
        ];
        for (sizes, expected) in [([1, 2], [0, 0, 2, 0]), ([2, 1], [0, 0, 0, 2])] {
            let new = [
                entry("Case.txt", false, sizes[0], 0),
                entry("case.txt", false, sizes[1], 0),
            ];
            for (left, right, counts) in [
                (&old[..], &new[..], expected),
                (
                    &old[..],
                    &new[..1],
                    [1, 0, expected[2] / 2, expected[3] / 2],
                ),
                (
                    &new[..1],
                    &old[..],
                    [0, 1, expected[2] / 2, expected[3] / 2],
                ),
            ] {
                assert_eq!(align(left, right, false).0.counts, counts);
                // Reversed enumeration exercises the recursive path without requiring
                // a case-sensitive test directory on the host filesystem.
                let raw = |rows: &[Entry]| {
                    rows.iter()
                        .rev()
                        .map(|row| listing::Raw {
                            name: row.name.as_str().into(),
                            size: row.size,
                            modified: row.modified,
                            attributes: row.attributes,
                            directory: row.directory,
                        })
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    compare_child_rows(
                        Path::new("old"),
                        Path::new("new"),
                        &raw(left),
                        &raw(right),
                        &mut Vec::new()
                    ),
                    counts[..3].iter().any(|&n| n != 0),
                );
            }
        }
    }

    #[test]
    fn a_folder_and_a_file_of_one_name_are_two_rows() {
        let (aligned, _) = align(
            &[entry("data", true, 0, 0)],
            &[entry("data", false, 1, 0)],
            false,
        );
        let kinds: Vec<i32> = aligned.diffs.iter().map(|d| d.kind).collect();
        assert_eq!(kinds, [2, 1]);
        assert_eq!(aligned.pairs.as_slice(), [[Some(0), None], [None, Some(0)]]);
    }
    #[test]
    fn which_cells_differ() {
        let with = |mut e: Entry, attributes: u32| {
            e.attributes = attributes;
            e
        };
        let old = [
            entry("dir", true, 0, 100),
            entry("t2", false, 1, 100),
            entry("t3", false, 1, 100),
            with(entry("r", false, 1, 100), 0x20),
            with(entry("n", false, 1, 100), 0x20),
        ];
        let new = [
            with(entry("dir", true, 4096, 103), 0x21),
            entry("t2", false, 1, 98),
            entry("t3", false, 1, 103),
            with(entry("r", false, 1, 100), 0x21),
            with(entry("n", false, 1, 100), 0xA0),
        ];
        let (aligned, shown) = align(&old, &new, false);
        let diff = |name: &str| {
            aligned.diffs[aligned
                .pairs
                .iter()
                .position(|p| shown[0][p[0].unwrap()].name == name)
                .unwrap()]
        };
        assert_eq!(diff("dir"), Diff::default(), "folder metadata is ignored");
        assert_eq!(
            diff("t2").kind,
            0,
            "2 s apart (either way) is the same time"
        );
        assert_eq!(
            diff("t3"),
            Diff {
                kind: 3,
                pending: false,
                unreadable: false,
                size: false,
                time: true,
                attr: false
            }
        );
        assert_eq!(
            diff("r"),
            Diff {
                kind: 3,
                pending: false,
                unreadable: false,
                size: false,
                time: false,
                attr: true
            },
            "read-only differs"
        );
        assert_eq!(
            diff("n").kind,
            0,
            "attributes other than A R H S are ignored"
        );
    }
    #[test]
    fn one_side_empty() {
        let new = [entry("a", false, 1, 0), entry("b", false, 1, 0)];
        let (aligned, shown) = align(&[], &new, false);
        assert_eq!(aligned.counts, [0, 2, 0, 0]);
        assert!(shown[0].is_empty());
        assert_eq!(aligned.rows[1], [0, 1]);
        let (aligned, shown) = align(&new, &[], true);
        assert_eq!(aligned.counts, [2, 0, 0, 0]);
        assert_eq!(shown[0].len(), 2);
    }
}
