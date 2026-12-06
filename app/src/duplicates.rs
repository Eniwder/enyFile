use crate::{Controller, Reply, compare, listing::Entry, post, props, rows::Snapshot};
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    fs::{self, File},
    hash::Hasher,
    io::{self, Read, Seek, SeekFrom},
    rc,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

#[derive(Default)]
pub(super) struct ResultRows {
    marks: HashMap<usize, String>,
    groups: usize,
    unreadable: usize,
}

pub(super) struct Scan {
    snapshot: Weak<Snapshot>,
    aligned: Option<rc::Weak<compare::Aligned>>,
    stop: Arc<AtomicBool>,
    exact: bool,
    result: Option<ResultRows>,
}

impl Scan {
    pub(super) fn matches(
        &self,
        data: &Arc<Snapshot>,
        aligned: Option<&rc::Rc<compare::Aligned>>,
    ) -> bool {
        self.snapshot.as_ptr() == Arc::as_ptr(data)
            && match (&self.aligned, aligned) {
                (None, None) => true,
                (Some(a), Some(b)) => a.as_ptr() == rc::Rc::as_ptr(b),
                _ => false,
            }
    }

    pub(super) fn mark(&self, index: usize, entry: &Entry) -> &str {
        match &self.result {
            Some(result) => result.marks.get(&index).map_or("", String::as_str),
            None if !entry.directory => "…",
            None => "",
        }
    }

    pub(super) fn summary(&self) -> String {
        let mode = if self.exact { "精密" } else { "簡易" };
        match &self.result {
            None => format!("{mode}で検査中…"),
            Some(result) if result.unreadable > 0 => {
                format!(
                    "{mode} {}組 / 確認不可 {}件",
                    result.groups, result.unreadable
                )
            }
            Some(result) => format!("{mode} {}組", result.groups),
        }
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Controller {
    pub(super) fn clear_duplicates(&self, p: usize) -> bool {
        let cleared = self.panes[p].model.duplicates.borrow_mut().take().is_some();
        if cleared {
            self.paint(p);
        }
        cleared
    }

    pub(super) fn toggle_duplicates(&mut self, p: usize) {
        if self.clear_duplicates(p) {
            return;
        }
        let slot = &mut self.duplicate_workers[p];
        if slot.as_ref().is_some_and(|worker| !worker.is_finished()) {
            self.message("前回の重複検査を停止しています");
            return;
        }
        let model = &self.panes[p].model;
        let data = model.data.borrow().clone();
        let (aligned, visible) =
            model
                .compare
                .borrow()
                .as_ref()
                .map_or((None, None), |(a, side)| {
                    (
                        Some(rc::Rc::downgrade(a)),
                        Some(
                            a.pairs
                                .iter()
                                .filter_map(|pair| pair[*side])
                                .collect::<Vec<_>>(),
                        ),
                    )
                });
        let exact = self.config.duplicates_exact;
        let stop = Arc::new(AtomicBool::new(false));
        let scan = Scan {
            snapshot: Arc::downgrade(&data),
            aligned,
            stop: stop.clone(),
            exact,
            result: None,
        };
        let worker = std::thread::Builder::new().spawn(move || {
            if let Some(result) = find(&data.rows, visible, exact, &stop) {
                post(Reply::Duplicates(p, stop, result));
            }
        });
        match worker {
            Ok(worker) => {
                *slot = Some(worker);
                *model.duplicates.borrow_mut() = Some(scan);
                self.paint(p);
            }
            Err(error) => self.fail(format!("重複検査を開始できません: {error}")),
        }
    }

    pub(super) fn duplicates_done(&self, p: usize, stop: Arc<AtomicBool>, result: ResultRows) {
        {
            let mut active = self.panes[p].model.duplicates.borrow_mut();
            let Some(scan) = active
                .as_mut()
                .filter(|scan| Arc::ptr_eq(&scan.stop, &stop))
            else {
                return;
            };
            scan.result = Some(result);
        }
        self.paint(p);
    }
}

const BLOCK: usize = 4096;

fn sample(file: &mut File, size: u64, stop: &AtomicBool) -> io::Result<u64> {
    let mut hash = DefaultHasher::new();
    let mut buffer = [0; BLOCK * 3];
    if size <= buffer.len() as u64 {
        let bytes = &mut buffer[..size as usize];
        file.read_exact(bytes)?;
        hash.write(bytes);
    } else {
        let end = size - BLOCK as u64;
        for offset in [0, end / 2, end] {
            if stop.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut buffer[..BLOCK])?;
            hash.write(&buffer[..BLOCK]);
        }
    }
    Ok(hash.finish())
}

fn read_candidate<T>(entry: &Entry, read: impl FnOnce(&mut File) -> Option<T>) -> Option<T> {
    let matches = |meta: &fs::Metadata| {
        meta.is_file() && meta.len() == entry.size && meta.modified().ok() == Some(entry.modified)
    };
    let own = fs::symlink_metadata(&*entry.path).ok()?;
    if !matches(&own) {
        return None;
    }
    let mut file = File::open(&*entry.path).ok()?;
    if !matches(&file.metadata().ok()?) {
        return None;
    }
    let value = read(&mut file)?;
    (matches(&file.metadata().ok()?) && matches(&fs::symlink_metadata(&*entry.path).ok()?))
        .then_some(value)
}

fn find(
    rows: &[Entry],
    visible: Option<Vec<usize>>,
    exact: bool,
    stop: &AtomicBool,
) -> Option<ResultRows> {
    let mut result = ResultRows::default();
    let mut sizes = HashMap::<_, Vec<_>>::new();
    let indices: Box<dyn Iterator<Item = usize>> = match visible {
        Some(visible) => Box::new(visible.into_iter()),
        None => Box::new(0..rows.len()),
    };
    for i in indices {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        if !rows[i].directory {
            sizes.entry(rows[i].size).or_default().push(i);
        }
    }
    let mut groups = Vec::new();
    for candidates in sizes.into_values().filter(|v| v.len() > 1) {
        let mut samples = HashMap::<_, Vec<_>>::new();
        for i in candidates {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let entry = &rows[i];
            match read_candidate(entry, |file| sample(file, entry.size, stop).ok()) {
                Some(key) => samples.entry(key).or_default().push(i),
                None => result.unreadable += 1,
            }
        }
        for candidates in samples.into_values().filter(|v| v.len() > 1) {
            if exact {
                let mut hashes = HashMap::<_, Vec<_>>::new();
                for i in candidates {
                    if stop.load(Ordering::Relaxed) {
                        return None;
                    }
                    match read_candidate(&rows[i], |file| {
                        props::hash_file(file, stop, |_| true).ok().flatten()
                    }) {
                        Some(key) => hashes.entry(key).or_default().push(i),
                        None => result.unreadable += 1,
                    }
                }
                groups.extend(hashes.into_values().filter(|v| v.len() > 1));
            } else {
                groups.push(candidates);
            }
        }
    }
    // Number groups by their first position in the listing, independent of hash map order.
    groups.sort_unstable_by_key(|group| group[0]);
    result.groups = groups.len();
    for (number, group) in groups.into_iter().enumerate() {
        let mark = (number + 1).to_string();
        for i in group {
            result.marks.insert(i, mark.clone());
        }
    }
    (!stop.load(Ordering::Relaxed)).then_some(result)
}

pub(super) type Workers = [Option<JoinHandle<()>>; 4];
