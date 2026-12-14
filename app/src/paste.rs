//! Paste planning. Conflicts are asked one at a time (NexusFile style); "merge" walks into
//! folders and asks about their contents the same way. Nothing is changed until every
//! question is answered, so Cancel at any point leaves the file system untouched.
//! Runs on a worker thread: it stats and lists folders, and blocks while the user decides.
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Meta {
    pub directory: bool,
    pub folder_link: bool,
    pub size: u64,
    pub modified: SystemTime,
}
/// Only confirmed overwrites need an extra identity lookup, not every listed item.
pub struct Overwrite {
    meta: Meta,
    id: Option<crate::pathid::Ident>,
}
fn meta(path: &Path) -> Option<Meta> {
    let own = std::fs::symlink_metadata(path).ok()?;
    let link = own.file_type().is_symlink();
    let m = if link {
        std::fs::metadata(path).ok()?
    } else {
        own
    };
    Some(Meta {
        directory: m.is_dir(),
        folder_link: link && m.is_dir(),
        size: m.len(),
        modified: m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    File,
    Folder,
    /// The existing item's type differs or could not be read.
    Mismatch,
    /// The name is already reserved by an earlier operation in this paste.
    Planned,
}
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Overwrite,
    /// Overwrite when the incoming file is newer, otherwise skip.
    Newer,
    Skip,
    Rename(String),
    Merge,
    /// Set the existing folder aside, paste, then delete it (not via the Recycle Bin).
    /// Folders only; the incoming folder may lie inside the existing one.
    Replace,
    Cancel,
}
pub struct Question {
    pub kind: Kind,
    pub moved: bool,
    pub source: PathBuf,
    pub target: PathBuf,
    pub from: Meta,
    pub to: Option<Meta>,
    pub auto_name: String,
    /// The existing folder has a file ID: without one, a swap before the paste runs could
    /// not be detected, so it cannot be merged or replaced.
    pub identified: bool,
    /// Lower-cased names a rename may not use in the target folder.
    pub taken: HashSet<String>,
}

/// One copy/move into an existing folder; `name` is Some for a rename.
pub struct Op {
    pub source: PathBuf,
    pub dir: PathBuf,
    pub name: Option<String>,
    /// The target did not exist when planned; executing must not overwrite one.
    pub fresh: bool,
    /// The existing file as it was when the user chose to overwrite it; executing must not
    /// overwrite anything else (another app may have changed it while the dialog was open).
    pub overwrites: Option<Overwrite>,
}
impl Op {
    pub fn target(&self) -> PathBuf {
        self.dir.join(match &self.name {
            Some(n) => std::ffi::OsStr::new(n.as_str()),
            None => self.source.file_name().unwrap(),
        })
    }
}
pub struct Replacement {
    pub path: PathBuf,
    pub id: crate::pathid::Ident,
}

pub(super) struct Merge {
    source: PathBuf,
    source_id: crate::pathid::Ident,
    target: PathBuf,
    target_id: crate::pathid::Ident,
}

#[derive(Default)]
pub struct Plan {
    pub moved: bool,
    /// Existing items replaced (deleted, not recycled, after pasting), with the object each
    /// one was when the user chose to replace it.
    pub replacements: Vec<Replacement>,
    /// Items left out because the destination is the item itself or lies inside it.
    pub inside: usize,
    pub ops: Vec<Op>,
    /// Innermost first so a move can remove empty source directories bottom up.
    pub(super) merges: Vec<Merge>,
    pub skipped: bool,
}

fn fold(name: &str) -> String {
    name.to_lowercase()
}
const INVALID: &[char] = &['\\', '/', ':', '*', '?', '"', '<', '>', '|'];
/// Why `name` cannot be used as a new name, if it cannot.
pub fn name_error(name: &str, taken: &HashSet<String>) -> Option<&'static str> {
    if name.trim().is_empty() {
        Some("名前を入力してください")
    } else if name.contains(INVALID) || name.chars().any(char::is_control) {
        Some("使えない文字が含まれています")
    } else if name.ends_with(['.', ' ']) {
        Some("末尾に . や空白は使えません")
    } else if crate::shell::is_device_name(name) {
        Some("Windowsの予約名です")
    } else if taken.contains(&fold(name)) {
        Some("同じ名前が既にあります")
    } else {
        None
    }
}
/// Byte length of the part before the extension (folders: the whole name).
pub fn stem_len(name: &str, directory: bool) -> usize {
    match name.rfind('.') {
        Some(dot) if dot > 0 && !directory => dot,
        _ => name.len(),
    }
}
/// "name (2).ext", like Explorer's "keep both".
pub fn auto_name(name: &str, directory: bool, taken: &HashSet<String>) -> String {
    available_name(name, directory, |name| taken.contains(name))
}

fn available_name(name: &str, directory: bool, taken: impl Fn(&str) -> bool) -> String {
    let (stem, ext) = name.split_at(stem_len(name, directory));
    (2..)
        .map(|n| format!("{stem} ({n}){ext}"))
        .find(|candidate| !taken(&fold(candidate)))
        .unwrap()
}

#[derive(Clone, Copy)]
enum DestinationName {
    Existing,
    Planned,
}

struct Planner<'a> {
    plan: Plan,
    /// Aliases and case variants of a destination share the same reservations.
    names: HashMap<crate::pathid::Ident, HashMap<String, DestinationName>>,
    rules: HashMap<Kind, Answer>,
    ask: &'a mut dyn FnMut(Question) -> (Answer, bool),
    ids: crate::pathid::Idents,
}
struct Cancelled;
impl Planner<'_> {
    fn names(&mut self, dir: &Path) -> Result<&mut HashMap<String, DestinationName>, String> {
        let id = self
            .ids
            .get(dir)
            .ok_or_else(|| format!("貼り付け先を識別できません: {}", dir.display()))?;
        match self.names.entry(id) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let set = std::fs::read_dir(dir)
                    .map_err(|e| format!("{}: {e}", dir.display()))?
                    .map(|entry| {
                        entry.map(|e| {
                            (
                                fold(&e.file_name().to_string_lossy()),
                                DestinationName::Existing,
                            )
                        })
                    })
                    .collect::<Result<HashMap<_, _>, _>>()
                    .map_err(|e| format!("{}: {e}", dir.display()))?;
                Ok(entry.insert(set))
            }
        }
    }
    fn push(&mut self, source: &Path, dir: &Path, name: Option<String>, fresh: bool) {
        self.plan.ops.push(Op {
            source: source.to_path_buf(),
            dir: dir.to_path_buf(),
            name,
            fresh,
            overwrites: None,
        });
    }
    fn place(&mut self, source: &Path, dir: &Path) -> Result<Result<(), Cancelled>, String> {
        let name = source
            .file_name()
            .ok_or_else(|| format!("{} は貼り付けできません", source.display()))?
            .to_string_lossy()
            .into_owned();
        // A folder cannot go into itself or below itself (Windows refuses, and a Replace
        // first would already have deleted something): left out before any question.
        if inside(dir, source, &mut self.ids)? {
            self.plan.inside += 1;
            self.plan.skipped = true;
            return Ok(Ok(()));
        }
        let folded = fold(&name);
        let names = self.names(dir)?;
        let Some(destination) = names.get(&folded).copied() else {
            names.insert(folded, DestinationName::Planned);
            self.push(source, dir, None, true);
            return Ok(Ok(()));
        };
        let target = dir.join(&name);
        let from = meta(source).ok_or_else(|| format!("{name} が見つかりません"))?;
        // The item is already here (copied from this folder along with items from others):
        // a copy becomes "name (2)" as when everything comes from this folder; a move has
        // nothing to do. Asking would offer Replace / Overwrite of the item with itself.
        let existing = matches!(destination, DestinationName::Existing);
        if existing && self.ids.same(source, &target) == Some(true) {
            if !self.plan.moved {
                let names = self.names(dir)?;
                let auto = available_name(&name, from.directory, |key| names.contains_key(key));
                names.insert(fold(&auto), DestinationName::Planned);
                self.push(source, dir, Some(auto), true);
            }
            return Ok(Ok(()));
        }
        let to = existing.then(|| meta(&target)).flatten();
        let kind = match (
            destination,
            from.directory,
            to.as_ref().map(|m| m.directory),
        ) {
            (DestinationName::Planned, _, _) => Kind::Planned,
            (_, true, Some(true)) => Kind::Folder,
            (_, false, Some(false)) => Kind::File,
            _ => Kind::Mismatch,
        };
        // Capture before asking: looking up after the answer would accept a swap
        // made while the confirmation was open. The planner already cached this ID.
        let target_id = if kind == Kind::Folder {
            crate::pathid::ident(&target)
        } else if kind == Kind::File {
            self.ids.get(&target)
        } else {
            None
        };
        // Ask again if the folder cannot safely be merged or replaced.
        let rule = self
            .rules
            .get(&kind)
            // Merging a junction acts on its target, potentially outside either tree.
            .filter(|rule| {
                !matches!(rule, Answer::Merge)
                    || !(from.folder_link || to.as_ref().is_some_and(|m| m.folder_link))
            })
            .filter(|rule| !matches!(rule, Answer::Merge | Answer::Replace) || target_id.is_some())
            .cloned();
        let answer = match rule {
            Some(Answer::Rename(_)) => {
                let names = self.names(dir)?;
                Answer::Rename(available_name(&name, from.directory, |key| {
                    names.contains_key(key)
                }))
            }
            Some(rule) => rule,
            None => {
                let taken = self.names(dir)?.keys().cloned().collect();
                let auto = auto_name(&name, from.directory, &taken);
                let (answer, all) = (self.ask)(Question {
                    kind,
                    moved: self.plan.moved,
                    source: source.to_path_buf(),
                    target: target.clone(),
                    from: from.clone(),
                    to: to.clone(),
                    auto_name: auto,
                    identified: target_id.is_some(),
                    taken,
                });
                if all && matches!(kind, Kind::File | Kind::Folder) && answer != Answer::Cancel {
                    self.rules.insert(kind, answer.clone());
                }
                answer
            }
        };
        match answer {
            Answer::Cancel => return Ok(Err(Cancelled)),
            Answer::Skip => self.plan.skipped = true,
            Answer::Newer if to.as_ref().is_some_and(|m| from.modified <= m.modified) => {
                self.plan.skipped = true;
            }
            Answer::Overwrite | Answer::Newer if kind == Kind::File => {
                if self.ids.same(source, &target) != Some(false) {
                    return Err(format!(
                        "上書き元と上書き先を別のファイルと確認できません: {name}"
                    ));
                }
                self.push(source, dir, None, false);
                self.plan.ops.last_mut().unwrap().overwrites = Some(Overwrite {
                    meta: to.unwrap(),
                    id: target_id,
                });
                self.names(dir)?.insert(folded, DestinationName::Planned);
            }
            Answer::Rename(new) => {
                if let Some(error) = name_error(&new, &HashSet::new()) {
                    return Err(error.into());
                }
                let Entry::Vacant(slot) = self.names(dir)?.entry(fold(&new)) else {
                    return Err("同じ名前が既にあります".into());
                };
                slot.insert(DestinationName::Planned);
                self.push(source, dir, Some(new), true);
            }
            Answer::Merge if kind == Kind::Folder => {
                // inside() cached the source identity before the question.
                let source_id = self
                    .ids
                    .get(source)
                    .ok_or_else(|| format!("結合元を識別できません: {}", source.display()))?;
                let target_id = target_id
                    .ok_or_else(|| format!("結合先を識別できません: {}", target.display()))?;
                let mut children: Vec<PathBuf> = std::fs::read_dir(source)
                    .map_err(|e| format!("{}: {e}", source.display()))?
                    .map(|e| e.map(|e| e.path()))
                    .collect::<Result<_, _>>()
                    .map_err(|e| format!("{}: {e}", source.display()))?;
                children.sort();
                for child in children {
                    if let Err(c) = self.place(&child, &target)? {
                        return Ok(Err(c));
                    }
                }
                self.plan.merges.push(Merge {
                    source: source.to_path_buf(),
                    source_id,
                    target,
                    target_id,
                });
            }
            Answer::Replace if kind == Kind::Folder => {
                let id = target_id.ok_or_else(|| {
                    format!(
                        "置換するフォルダを識別できないため中止しました: {}",
                        target.display()
                    )
                })?;
                self.plan
                    .replacements
                    .push(Replacement { path: target, id });
                self.push(source, dir, None, false);
                self.names(dir)?.insert(folded, DestinationName::Planned);
            }
            // Overwrite/merge across a file/folder mismatch is not offered; treat as skip.
            _ => self.plan.skipped = true,
        }
        Ok(Ok(()))
    }
}

/// Plans pasting `sources` into `dir`, asking `ask` about each conflict. `ask` returns the
/// answer and whether to apply it to all later conflicts of the same kind.
/// Ok(None) means the user cancelled.
pub fn plan(
    sources: &[PathBuf],
    dir: &Path,
    moved: bool,
    ask: &mut dyn FnMut(Question) -> (Answer, bool),
) -> Result<Option<Plan>, String> {
    let mut planner = Planner {
        plan: Plan {
            moved,
            ..Plan::default()
        },
        names: HashMap::new(),
        rules: HashMap::new(),
        ask,
        ids: crate::pathid::Idents::default(),
    };
    for source in sources {
        if planner.place(source, dir)?.is_err() {
            return Ok(None);
        }
    }
    Ok(Some(planner.plan))
}
fn inside(inner: &Path, outer: &Path, ids: &mut crate::pathid::Idents) -> Result<bool, String> {
    ids.within(inner, outer).ok_or_else(|| {
        format!(
            "パスの包含関係を確認できないため中止しました: {} / {}",
            inner.display(),
            outer.display()
        )
    })
}

/// `inner` relative to `outer`, both resolved as the file system names them now.
fn below(inner: &Path, outer: &Path) -> Option<PathBuf> {
    let (inner, outer) = (
        std::fs::canonicalize(inner).ok()?,
        std::fs::canonicalize(outer).ok()?,
    );
    let rest = inner.strip_prefix(&outer).ok()?;
    (!rest.as_os_str().is_empty()).then(|| rest.to_path_buf())
}
impl Plan {
    pub fn merged_sources(&self) -> impl Iterator<Item = &Path> {
        self.merges
            .iter()
            .filter(|_| self.moved)
            .map(|m| m.source.as_path())
    }
    /// Something appeared where we planned to create a new item, or a file to overwrite is
    /// no longer the one the user saw: executing would overwrite what nobody chose to.
    pub fn changed(&self) -> bool {
        self.ops.iter().any(|op| match &op.overwrites {
            Some(seen) => meta(&op.target()).as_ref() != Some(&seen.meta)
                || seen.id.is_none()
                || crate::pathid::ident(&op.target()) != seen.id,
            // Errors other than absence are not evidence that creating here is safe.
            None => op.fresh && !matches!(std::fs::symlink_metadata(op.target()), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        })
    }
    /// Checked right before anything is renamed or written, with the disk as it is now
    /// (the user may have taken a while to answer): why the paste must not run, or for each
    /// op whose source lies inside an item being replaced, that item's index in `remove` and
    /// the path below it, to find the source again once the item is set aside.
    pub fn verify(&self) -> Result<Vec<Option<(usize, PathBuf)>>, String> {
        if self.changed() {
            return Err("確認中に貼り付け先が変わったため中止しました".into());
        }
        // All up front: a refusal halfway through would leave items set aside.
        let paths = self
            .replacements
            .iter()
            .map(|replacement| &replacement.path)
            .chain(self.ops.iter().flat_map(|op| [&op.source, &op.dir]));
        for path in paths {
            crate::shell::os_path(path)?;
        }
        let mut ids = crate::pathid::Idents::default();
        for m in &self.merges {
            for (path, id) in [(&m.source, m.source_id), (&m.target, m.target_id)] {
                if ids.get(path) != Some(id) {
                    return Err(format!(
                        "結合するフォルダが確認後に変わったため中止しました: {}",
                        path.display()
                    ));
                }
            }
        }
        // Replacing deletes the whole folder: without an ID a swap could not be told apart.
        for Replacement { path, id } in &self.replacements {
            if self.merges.iter().any(|merge| merge.target_id == *id) {
                return Err(format!(
                    "結合先と同じフォルダを置換できません: {}",
                    path.display()
                ));
            }
            if crate::pathid::ident(path) != Some(*id) {
                return Err(format!(
                    "置換するフォルダが確認後に変わったため中止しました: {}",
                    path.display()
                ));
            }
        }
        // Shell and direct moves can run in different orders. No source may
        // depend on the old contents of a file this batch will overwrite.
        let overwritten: HashSet<_> = self
            .ops
            .iter()
            .filter_map(|op| op.overwrites.as_ref()?.id)
            .collect();
        let mut sources = HashSet::new();
        let mut destinations = HashSet::new();
        for op in &self.ops {
            let id = ids
                .get(&op.source)
                .ok_or_else(|| format!("貼り付け元を識別できません: {}", op.source.display()))?;
            if overwritten.contains(&id) {
                return Err(format!(
                    "貼り付け元を上書きすることになるため中止しました: {}",
                    op.source.display()
                ));
            }
            if op.overwrites.is_some() && ids.same(&op.source, &op.target()) != Some(false) {
                return Err(format!(
                    "上書き元と上書き先を別のファイルと確認できません: {}",
                    op.source.display()
                ));
            }
            sources.insert(id);
            destinations.insert(&op.dir);
        }
        // A merge through a junction can write inside a different source tree.
        for dir in destinations {
            if ids.within_any(dir, |id| sources.contains(&id)) != Some(false) {
                return Err(format!(
                    "貼り付け元の外にあると確認できないため中止しました: {}",
                    dir.display()
                ));
            }
        }
        let mut displaced = Vec::new();
        for op in &self.ops {
            let mut enclosing = None;
            for (i, Replacement { path, .. }) in self.replacements.iter().enumerate() {
                if inside(&op.source, path, &mut ids)? && enclosing.is_none() {
                    enclosing = Some(i);
                }
            }
            let Some(i) = enclosing else {
                displaced.push(None);
                continue;
            };
            // A source must still be reachable after its enclosing folder is set aside.
            let path = &self.replacements[i].path;
            let below = (ids.same(&op.source, path) == Some(false))
                .then(|| below(&op.source, path))
                .flatten();
            match below {
                Some(rest) => displaced.push(Some((i, rest))),
                None => {
                    return Err(format!(
                        "貼り付け元を削除することになるため中止しました: {}",
                        op.source.display()
                    ));
                }
            }
        }
        Ok(displaced)
    }
    /// After a move: remove merged source folders that ended up empty (skipped items stay).
    /// A junction or folder symlink is left alone: removing the link succeeds whatever its
    /// target holds, and the user moved the contents, not the link.
    pub fn remove_emptied(&self) -> Vec<&Path> {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        let mut removed = Vec::new();
        for m in self.merges.iter().filter(|_| self.moved) {
            let dir = &m.source;
            let link = std::fs::symlink_metadata(dir).map_or(true, |m| {
                m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            });
            if !link
                && crate::pathid::ident(dir) == Some(m.source_id)
                && std::fs::remove_dir(dir).is_ok()
            {
                removed.push(dir.as_path());
            }
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn fixture(tag: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!("enyfile-paste-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, text) in [
            ("src/Folder/inner.txt", Some("new")),
            ("src/Folder/sub/deep.txt", Some("deep")),
            ("src/a.txt", Some("a")),
            ("dst/Folder/inner.txt", Some("old")),
            ("dst/Folder/keep.txt", Some("keep")),
            ("dst/a.txt", Some("a-old")),
            ("dst/a (2).txt", Some("taken")),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            if let Some(text) = text {
                std::fs::write(path, text).unwrap();
            }
        }
        Fixture(root)
    }
    fn names(plan: &Plan) -> Vec<String> {
        plan.ops
            .iter()
            .map(|op| {
                let t = op.target();
                format!(
                    "{}/{}",
                    t.parent().unwrap().file_name().unwrap().to_string_lossy(),
                    t.file_name().unwrap().to_string_lossy()
                )
            })
            .collect()
    }
    #[test]
    fn merge_refuses_a_swapped_destination_even_with_only_fresh_children() {
        for moved in [false, true] {
            let f = fixture("merge-swap");
            let dst = f.0.join("dst");
            let target = dst.join("Folder");
            std::fs::remove_file(target.join("inner.txt")).unwrap();
            let plan = plan(&[f.0.join("src/Folder")], &dst, moved, &mut |q| {
                assert_eq!(q.kind, Kind::Folder);
                (Answer::Merge, true)
            })
            .unwrap()
            .unwrap();
            assert!(plan.verify().is_ok());
            std::fs::rename(&target, dst.join("original")).unwrap();
            std::fs::create_dir(&target).unwrap();
            assert!(!plan.changed());
            assert!(plan.verify().is_err());
        }
    }
    #[test]
    fn move_keeps_a_replacement_at_the_merge_source() {
        let f = fixture("merge-source-swap");
        let source = f.0.join("src/Folder");
        let plan = plan(
            std::slice::from_ref(&source),
            &f.0.join("dst"),
            true,
            &mut |_| {
                std::fs::rename(&source, f.0.join("src/original")).unwrap();
                std::fs::create_dir(&source).unwrap();
                (Answer::Merge, false)
            },
        )
        .unwrap()
        .unwrap();
        assert!(plan.verify().is_err());
        assert!(plan.remove_emptied().is_empty());
        assert!(source.is_dir());
    }
    #[test]
    fn a_merge_target_can_be_merged_again_but_not_replaced() {
        let f = fixture("merge-replace");
        let second = f.0.join("second/Folder");
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("more.txt"), "more").unwrap();
        let sources = [f.0.join("src/Folder"), second];
        for action in [Answer::Merge, Answer::Replace] {
            let plan = plan(&sources, &f.0.join("dst"), false, &mut |q| {
                let answer = if q.source == sources[1] {
                    action.clone()
                } else if q.kind == Kind::Folder {
                    Answer::Merge
                } else {
                    Answer::Skip
                };
                (answer, false)
            })
            .unwrap()
            .unwrap();
            assert_eq!(plan.verify().is_ok(), action == Answer::Merge);
        }
    }
    #[test]
    fn merge_recurses_and_asks_each_conflict() {
        let f = fixture("merge");
        let sources = [f.0.join("src/Folder"), f.0.join("src/a.txt")];
        let mut asked = Vec::new();
        let plan = plan(&sources, &f.0.join("dst"), false, &mut |q| {
            asked.push((
                q.kind,
                q.target.file_name().unwrap().to_string_lossy().into_owned(),
                q.auto_name.clone(),
            ));
            match q.kind {
                Kind::Folder => (Answer::Merge, false),
                _ if q.target.ends_with("inner.txt") => (Answer::Overwrite, false),
                _ => (Answer::Rename(q.auto_name.clone()), false),
            }
        })
        .unwrap()
        .unwrap();
        assert_eq!(
            asked,
            [
                (Kind::Folder, "Folder".into(), "Folder (2)".into()),
                (Kind::File, "inner.txt".into(), "inner (2).txt".into()),
                (Kind::File, "a.txt".into(), "a (3).txt".into()),
            ]
        );
        assert_eq!(
            names(&plan),
            ["Folder/inner.txt", "Folder/sub", "dst/a (3).txt"]
        );
        assert!(plan.replacements.is_empty() && !plan.skipped && !plan.changed());
    }
    #[test]
    fn overwrite_cannot_destroy_another_source_in_the_batch() {
        let f = fixture("overwrite-source");
        let dst = f.0.join("dst");
        let sources = [f.0.join("src/a.txt"), dst.join("a.txt")];
        for moved in [false, true] {
            let plan = plan(&sources, &dst, moved, &mut |q| match q.kind {
                Kind::File => (Answer::Overwrite, false),
                Kind::Planned => (Answer::Rename("b.txt".into()), false),
                _ => unreachable!(),
            })
            .unwrap()
            .unwrap();
            assert_eq!(names(&plan), ["dst/a.txt", "dst/b.txt"]);
            assert!(!plan.changed());
            assert!(plan.verify().unwrap_err().contains("貼り付け元を上書き"));
        }
    }
    #[test]
    fn case_variants_of_a_merge_target_share_name_reservations() {
        let f = fixture("merge-alias");
        let dst = f.0.join("dst");
        let second = f.0.join("second/folder");
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("inner.txt"), "second").unwrap();
        let mut asked = Vec::new();
        let plan = plan(&[f.0.join("src/Folder"), second], &dst, true, &mut |q| {
            asked.push(q.kind);
            match q.kind {
                Kind::Folder => (Answer::Merge, true),
                Kind::File => (Answer::Overwrite, true),
                Kind::Planned => (Answer::Rename(q.auto_name), false),
                Kind::Mismatch => unreachable!(),
            }
        })
        .unwrap()
        .unwrap();
        assert_eq!(asked, [Kind::Folder, Kind::File, Kind::Planned]);
        assert!(plan.ops.last().unwrap().target().ends_with("inner (2).txt"));
        assert!(plan.verify().is_ok());
    }
    #[test]
    fn planned_name_conflicts_ask_even_after_an_overwrite_rule() {
        let _ole = crate::shell::Apartment::new().unwrap();
        for moved in [false, true] {
            let f = fixture(if moved {
                "planned-move"
            } else {
                "planned-copy"
            });
            let dst = f.0.join("dst");
            let mut sources = vec![f.0.join("src").join("a.txt")];
            for (parent, name) in [("one", "b.txt"), ("two", "b.txt"), ("three", "b.txt")] {
                let source = f.0.join(parent).join(name);
                std::fs::create_dir(source.parent().unwrap()).unwrap();
                std::fs::write(&source, parent).unwrap();
                sources.push(source);
            }
            let mut asked = 0;
            let plan = plan(&sources, &dst, moved, &mut |q| {
                asked += 1;
                match asked {
                    1 => {
                        assert_eq!(q.kind, Kind::File);
                        assert!(q.to.is_some());
                        (Answer::Overwrite, true)
                    }
                    2 => {
                        assert_eq!(q.kind, Kind::Planned);
                        assert!(q.to.is_none() && !q.identified);
                        assert!(name_error("a (2).txt", &q.taken).is_some());
                        assert!(name_error("B.TXT", &q.taken).is_some());
                        (Answer::Rename(q.auto_name), true)
                    }
                    3 => {
                        assert_eq!(q.kind, Kind::Planned);
                        assert!(name_error("b (2).txt", &q.taken).is_some());
                        (Answer::Skip, false)
                    }
                    _ => unreachable!(),
                }
            })
            .unwrap()
            .unwrap();
            assert_eq!(asked, 3);
            assert!(plan.skipped);
            let result = crate::shell::transfer(&plan, None, &mut Default::default()).unwrap();
            assert!(!result.aborted && !result.missed);
            assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"a");
            assert_eq!(std::fs::read(dst.join("b.txt")).unwrap(), b"one");
            assert_eq!(std::fs::read(dst.join("b (2).txt")).unwrap(), b"two");
            assert_eq!(std::fs::read(&sources[3]).unwrap(), b"three");
            assert_eq!(sources[1].exists(), !moved);
            assert_eq!(sources[2].exists(), !moved);
        }
    }

    #[test]
    fn cancelling_a_planned_conflict_discards_the_whole_plan() {
        let f = fixture("planned-cancel");
        let dst = f.0.join("dst");
        let first = f.0.join("src/a.txt");
        let second = f.0.join("other/a.txt");
        std::fs::create_dir(second.parent().unwrap()).unwrap();
        std::fs::write(&second, "other").unwrap();
        let mut asked = 0;
        let cancelled = plan(&[first.clone(), second.clone()], &dst, true, &mut |q| {
            asked += 1;
            match asked {
                1 => {
                    assert_eq!(q.kind, Kind::File);
                    (Answer::Overwrite, true)
                }
                2 => {
                    assert_eq!(q.kind, Kind::Planned);
                    (Answer::Cancel, false)
                }
                _ => unreachable!(),
            }
        })
        .unwrap();
        assert!(cancelled.is_none());
        assert_eq!(asked, 2);
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"a-old");
        assert_eq!(std::fs::read(first).unwrap(), b"a");
        assert_eq!(std::fs::read(second).unwrap(), b"other");
    }

    #[test]
    fn apply_to_all_cancel_and_replace() {
        let f = fixture("rules");
        let sources = [f.0.join("src/Folder"), f.0.join("src/a.txt")];
        // Replace for folders; cancel on the next question leaves no plan at all.
        let mut count = 0;
        let cancelled = plan(&sources, &f.0.join("dst"), false, &mut |q| {
            count += 1;
            if q.kind == Kind::Folder {
                (Answer::Replace, true)
            } else {
                (Answer::Cancel, false)
            }
        })
        .unwrap();
        assert!(cancelled.is_none() && count == 2);
        // "Rename, apply to all" for files does not ask again.
        let mut asked = 0;
        let plan = plan(&sources, &f.0.join("dst"), false, &mut |q| {
            asked += 1;
            match q.kind {
                Kind::Folder => (Answer::Merge, false),
                _ => (Answer::Rename(q.auto_name.clone()), true),
            }
        })
        .unwrap()
        .unwrap();
        assert_eq!(asked, 2);
        assert_eq!(
            names(&plan),
            ["Folder/inner (2).txt", "Folder/sub", "dst/a (3).txt"]
        );
        // Newer-only skips an older incoming file.
        let older = plan_newer(&f);
        assert!(older.skipped && older.ops.is_empty());
    }
    fn plan_newer(f: &Fixture) -> Plan {
        let old = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(f.0.join("src/a.txt"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        plan(
            &[f.0.join("src/a.txt")],
            &f.0.join("dst"),
            false,
            &mut |_| (Answer::Newer, false),
        )
        .unwrap()
        .unwrap()
    }
    /// Audit #1: Replace must never delete what is being pasted.
    #[test]
    fn never_replace_the_source() {
        let f = fixture("self");
        let root = std::fs::canonicalize(&f.0).unwrap();
        for dir in [r"w\Folder\Folder", r"w\B", r"x\B"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join(r"w\Folder\Folder\inner.txt"), "inner").unwrap();
        // (a) Folder\Folder pasted next to Folder, with "Replace, apply to all" from B: it
        // is replaced too, and verify says where to find the source once Folder is set
        // aside (shell::tests::replace_with_a_folder_inside_it runs it).
        let nested = crate::shell::shell_path(&root.join(r"w\Folder\Folder"));
        let mut asked = 0;
        let replaced = plan(
            &[root.join(r"x\B"), nested.clone()],
            &root.join("w"),
            false,
            &mut |_| {
                asked += 1;
                (Answer::Replace, true)
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(asked, 1);
        assert!(
            replaced
                .replacements
                .iter()
                .map(|item| &item.path)
                .eq([&root.join(r"w\B"), &root.join(r"w\Folder")])
        );
        assert_eq!(
            replaced.verify().unwrap(),
            [None, Some((1, PathBuf::from("Folder")))]
        );
        // (b) An item already in the destination: a copy is duplicated without a question,
        // a move does nothing.
        let here = root.join(r"dst\a.txt");
        let mut questions = 0;
        let copy = plan(
            &[crate::shell::shell_path(&here), f.0.join("src/a.txt")],
            &root.join("dst"),
            false,
            &mut |_| {
                questions += 1;
                (Answer::Skip, false)
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(names(&copy)[0], "dst/a (3).txt", "\"a (2).txt\" is taken");
        assert_eq!(questions, 1, "only src/a.txt is asked about");
        let moved = plan(
            std::slice::from_ref(&here),
            &root.join("dst"),
            true,
            &mut |_| unreachable!(),
        )
        .unwrap()
        .unwrap();
        assert!(moved.ops.is_empty() && moved.replacements.is_empty());
        // A hand-made plan that replaces the source with itself is refused before anything runs.
        let bad = Plan {
            replacements: vec![Replacement {
                path: nested.clone(),
                id: crate::pathid::ident(&nested).unwrap(),
            }],
            ops: vec![Op {
                source: nested,
                dir: root.join("x"),
                name: None,
                fresh: false,
                overwrites: None,
            }],
            ..Plan::default()
        };
        assert!(bad.verify().unwrap_err().contains("貼り付け元を削除"));
        assert!(root.join(r"w\Folder\Folder\inner.txt").exists());
    }
    /// A folder to replace must still have the ID captured before confirmation.
    #[test]
    fn replace_only_an_identified_folder() {
        let f = fixture("identified");
        let replace = || {
            plan(
                &[f.0.join("src/Folder")],
                &f.0.join("dst"),
                false,
                &mut |q| {
                    assert!(q.identified);
                    (Answer::Replace, false)
                },
            )
            .unwrap()
            .unwrap()
        };
        let ok = replace();
        assert!(ok.verify().is_ok());
        // Deleted and made again under the same name: another folder.
        let swapped = replace();
        std::fs::remove_dir_all(f.0.join("dst/Folder")).unwrap();
        std::fs::create_dir(f.0.join("dst/Folder")).unwrap();
        assert!(swapped.verify().unwrap_err().contains("確認後に変わった"));
        std::fs::remove_dir(f.0.join("dst/Folder")).unwrap();
        assert!(swapped.verify().is_err());
    }
    /// Audit #4: a file changed after the user chose to overwrite it is not overwritten.
    #[test]
    fn overwrite_only_what_was_confirmed() {
        let f = fixture("confirmed");
        let existing = f.0.join("dst/a.txt");
        for answer in [Answer::Overwrite, Answer::Newer] {
            // "Newer" needs the incoming file to be newer when asked.
            let newer = SystemTime::now() + std::time::Duration::from_secs(60);
            std::fs::File::options()
                .write(true)
                .open(f.0.join("src/a.txt"))
                .unwrap()
                .set_modified(newer)
                .unwrap();
            let plan = plan(
                &[f.0.join("src/a.txt")],
                &f.0.join("dst"),
                false,
                &mut |_| (answer.clone(), false),
            )
            .unwrap()
            .unwrap();
            assert_eq!(plan.ops.len(), 1);
            assert!(!plan.changed() && plan.verify().is_ok(), "{answer:?}");
            // Saved by another app while the dialog was open: same size, new time.
            let later = SystemTime::now() + std::time::Duration::from_secs(120);
            std::fs::File::options()
                .write(true)
                .open(&existing)
                .unwrap()
                .set_modified(later)
                .unwrap();
            assert!(plan.changed() && plan.verify().is_err(), "{answer:?}");
            std::fs::write(&existing, "a-old").unwrap();
        }
        // Deleted meanwhile: also not what the user chose to overwrite.
        let plan = plan(
            &[f.0.join("src/a.txt")],
            &f.0.join("dst"),
            false,
            &mut |_| (Answer::Overwrite, false),
        )
        .unwrap()
        .unwrap();
        std::fs::remove_file(&existing).unwrap();
        assert!(plan.changed());
    }
    #[test]
    fn overwrite_rejects_same_metadata_different_identity() {
        let f = fixture("identity");
        let existing = f.0.join("dst/a.txt");
        let seen = meta(&existing).unwrap();
        let planned = plan(
            &[f.0.join("src/a.txt")],
            &f.0.join("dst"),
            false,
            &mut |_| {
                // Keep the old object alive, so its ID cannot be reused.
                std::fs::rename(&existing, f.0.join("dst/old.txt")).unwrap();
                std::fs::write(&existing, b"other").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&existing)
                    .unwrap()
                    .set_modified(seen.modified)
                    .unwrap();
                (Answer::Overwrite, false)
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(meta(&existing), Some(seen));
        assert!(planned.changed());
        assert!(planned.verify().is_err());
        assert_eq!(std::fs::read(&existing).unwrap(), b"other");
        // Matching metadata alone cannot authorize an overwrite.
        let mut no_id = planned;
        no_id.ops[0].overwrites.as_mut().unwrap().id = None;
        assert!(no_id.changed());
        assert!(no_id.verify().is_err());
    }
    #[test]
    fn merge_unreadable_source_fails_before_any_transfer() {
        let f = fixture("merge-error");
        let source = f.0.join("src/Folder");
        let result = plan(
            std::slice::from_ref(&source),
            &f.0.join("dst"),
            true,
            &mut |_| {
                std::fs::rename(&source, f.0.join("src/aside")).unwrap();
                (Answer::Merge, false)
            },
        );
        assert!(result.is_err());
        assert_eq!(
            std::fs::read(f.0.join("dst/Folder/inner.txt")).unwrap(),
            b"old"
        );
        assert!(f.0.join("src/aside/sub/deep.txt").exists());
    }
    /// Audit #10: a merged source folder that is a junction keeps its link after a move.
    #[test]
    fn emptied_junction_is_kept() {
        let f = fixture("junction");
        let root = crate::shell::shell_path(&std::fs::canonicalize(&f.0).unwrap());
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        std::fs::write(root.join(r"elsewhere\inner.txt"), "real").unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(root.join(r"src\J"))
            .arg(root.join("elsewhere"))
            .output()
            .unwrap();
        assert!(made.status.success());
        std::fs::create_dir_all(root.join(r"dst\J")).unwrap();
        std::fs::write(root.join(r"dst\J\inner.txt"), "old").unwrap();
        // The junction is a merge destination inside another source in this batch.
        let mut sources = [root.join("elsewhere"), root.join(r"dst\J")];
        for _ in 0..2 {
            for moved in [false, true] {
                let batch = plan(&sources, &root.join("src"), moved, &mut |q| match q.kind {
                    Kind::Folder => (Answer::Merge, false),
                    Kind::File => (Answer::Overwrite, false),
                    _ => unreachable!(),
                })
                .unwrap()
                .unwrap();
                assert_eq!(batch.ops.len(), 2);
                assert!(batch.verify().unwrap_err().contains("貼り付け元の外"));
            }
            sources.reverse();
        }
        // Bulk merge applies to ordinary folders, never to either side of a link.
        for (src, dst) in [("src", "dst"), ("dst", "src")] {
            let sources = [root.join(src).join("Folder"), root.join(src).join("J")];
            let mut confirmed = false;
            let planned = plan(&sources, &root.join(dst), true, &mut |q| {
                if q.kind != Kind::Folder {
                    return (Answer::Skip, false);
                }
                if q.source == sources[1] {
                    assert_eq!(q.from.folder_link, src == "src");
                    assert_eq!(q.to.unwrap().folder_link, dst == "src");
                    confirmed = true;
                    return (Answer::Skip, false);
                }
                (Answer::Merge, true)
            })
            .unwrap()
            .unwrap();
            assert!(confirmed && planned.skipped);
        }
        // Merge J, skip its only file: nothing moves, and J is "emptied" only through the link.
        let mut ask = |q: Question| {
            (
                if q.kind == Kind::Folder {
                    Answer::Merge
                } else {
                    Answer::Skip
                },
                false,
            )
        };
        let moved = plan(&[root.join(r"src\J")], &root.join("dst"), true, &mut ask)
            .unwrap()
            .unwrap();
        assert_eq!(
            moved.merged_sources().collect::<Vec<_>>(),
            [root.join(r"src\J")]
        );
        moved.remove_emptied();
        assert!(
            std::fs::symlink_metadata(root.join(r"src\J")).is_ok(),
            "junction removed"
        );
        assert!(root.join(r"src\J\inner.txt").is_file());
        // Even when the move really emptied the target, the link itself is not ours to remove.
        std::fs::remove_file(root.join(r"elsewhere\inner.txt")).unwrap();
        moved.remove_emptied();
        assert!(
            std::fs::symlink_metadata(root.join(r"src\J")).is_ok(),
            "empty junction removed"
        );
    }
    /// A folder pasted into itself or below itself is left out before any question.
    #[test]
    fn not_into_itself() {
        let f = fixture("inside");
        let folder = f.0.join("src/Folder");
        let mut asked = 0;
        let plan = plan(
            &[folder.clone(), f.0.join("src/a.txt")],
            &std::fs::canonicalize(folder.join("sub")).unwrap(),
            false,
            &mut |_| {
                asked += 1;
                (Answer::Skip, false)
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!((plan.inside, asked), (1, 0));
        assert_eq!(names(&plan), ["sub/a.txt"]);
        let into_itself = Plan {
            ops: vec![Op {
                source: folder.clone(),
                dir: folder.clone(),
                name: None,
                fresh: true,
                overwrites: None,
            }],
            ..Plan::default()
        };
        assert!(into_itself.verify().is_err());
    }
    #[test]
    fn rename_validation() {
        let taken: HashSet<String> = ["a.txt", "a (2).txt"].map(String::from).into();
        for (name, ok) in [
            ("A.TXT", false),
            ("a (2).txt", false),
            ("x?.txt", false),
            ("x.", false),
            ("con.txt", false),
            ("CoM¹.txt", false),
            ("lpt² .txt", false),
            ("CONIN$", false),
            ("conout$.log", false),
            ("com0", false),
            ("COM10.txt", true),
            ("", false),
            ("a new.txt", true),
        ] {
            assert_eq!(name_error(name, &taken).is_none(), ok, "{name}");
        }
        assert_eq!(auto_name("a.txt", false, &taken), "a (3).txt");
        assert_eq!(auto_name("v1.2", true, &taken), "v1.2 (2)");
        assert_eq!(stem_len("日本語.txt", false), "日本語".len());
    }
}
