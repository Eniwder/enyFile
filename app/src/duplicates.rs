use crate::{
    Controller, Reply, compare,
    listing::{Entry, REMOTE_CONTENT_ATTRIBUTES},
    post, props,
    rows::Snapshot,
    shell,
};
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    fs::{self, File},
    hash::Hasher,
    io::{self, Read, Seek, SeekFrom},
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
    rc,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};
use windows::{
    Win32::{
        Foundation::ERROR_FILE_OFFLINE,
        Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_FLAG_OPEN_NO_RECALL, FindClose, FindFirstFileW, WIN32_FIND_DATAW,
        },
        System::SystemServices::IO_REPARSE_TAG_SYMLINK,
    },
    core::PCWSTR,
};

const EXCLUDED: &str = "—";

#[derive(Default)]
pub(super) struct ResultRows {
    marks: HashMap<usize, String>,
    groups: usize,
    unreadable: usize,
}

pub(super) struct Scan {
    snapshot: Weak<Snapshot>,
    pairs: Option<rc::Weak<Vec<[Option<usize>; 2]>>>,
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
            && match (&self.pairs, aligned) {
                (None, None) => true,
                (Some(a), Some(b)) => a.as_ptr() == rc::Rc::as_ptr(&b.pairs),
                _ => false,
            }
    }

    pub(super) fn mark(&self, index: usize, entry: &Entry) -> &str {
        if is_remote(entry.attributes) {
            return EXCLUDED;
        }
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
        let (pairs, visible) = model
            .compare
            .borrow()
            .as_ref()
            .map_or((None, None), |(a, side)| {
                (
                    Some(rc::Rc::downgrade(&a.pairs)),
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
            pairs,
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

fn is_remote(attributes: u32) -> bool {
    attributes & REMOTE_CONTENT_ATTRIBUTES != 0
}

#[derive(Debug, PartialEq, Eq)]
enum CandidateError {
    Remote,
    Unreadable,
}

impl From<io::Error> for CandidateError {
    fn from(error: io::Error) -> Self {
        if error.raw_os_error() == Some(ERROR_FILE_OFFLINE.0 as i32) {
            Self::Remote
        } else {
            Self::Unreadable
        }
    }
}

fn find_data(path: &Path) -> Result<WIN32_FIND_DATAW, CandidateError> {
    let wide: Vec<_> = shell::verbatim(path)
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: wide is NUL-terminated and data is writable for the duration of the call.
    let search = unsafe { FindFirstFileW(PCWSTR(wide.as_ptr()), &mut data) }.map_err(|error| {
        if error.code() == ERROR_FILE_OFFLINE.to_hresult() {
            CandidateError::Remote
        } else {
            CandidateError::Unreadable
        }
    })?;
    // SAFETY: FindFirstFileW succeeded and this is the only close of its search handle.
    let _ = unsafe { FindClose(search) };
    if is_remote(data.dwFileAttributes) {
        return Err(CandidateError::Remote);
    }
    Ok(data)
}

fn candidate_data(path: &Path) -> Result<(u64, u64), CandidateError> {
    let data = find_data(path)?;
    let attributes = data.dwFileAttributes;
    if attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0
        || (attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
            && data.dwReserved0 == IO_REPARSE_TAG_SYMLINK)
    {
        return Err(CandidateError::Unreadable);
    }
    let size = (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow);
    let time = data.ftLastWriteTime;
    let written = (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    Ok((size, written))
}

fn read_candidate<T>(
    entry: &Entry,
    read: impl FnOnce(&mut File) -> Result<T, CandidateError>,
) -> Result<T, CandidateError> {
    if is_remote(entry.attributes) {
        return Err(CandidateError::Remote);
    }
    // Directory enumeration can report RECALL_ON_OPEN even when handle metadata cannot.
    let before = candidate_data(&entry.path)?;
    if before.0 != entry.size {
        return Err(CandidateError::Unreadable);
    }
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_NO_RECALL.0)
        .open(&*entry.path)
    {
        Ok(file) => file,
        Err(error) => {
            candidate_data(&entry.path)?;
            return Err(error.into());
        }
    };
    let check_handle = |file: &File| {
        let meta = file.metadata()?;
        // In handle metadata this bit can mean EA (extended attributes).
        if is_remote(meta.file_attributes() & !FILE_ATTRIBUTE_RECALL_ON_OPEN.0) {
            return Err(CandidateError::Remote);
        }
        if !meta.is_file()
            || (meta.len(), meta.last_write_time()) != before
            || meta.modified().ok() != Some(entry.modified)
        {
            return Err(CandidateError::Unreadable);
        }
        Ok(())
    };
    check_handle(&file)?;
    let value = read(&mut file);
    if candidate_data(&entry.path)? != before {
        return Err(CandidateError::Unreadable);
    }
    check_handle(&file)?;
    value
}

impl ResultRows {
    fn record_error(&mut self, index: usize, error: CandidateError) {
        match error {
            CandidateError::Remote => {
                self.marks.insert(index, EXCLUDED.into());
            }
            CandidateError::Unreadable => self.unreadable += 1,
        }
    }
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
        if !rows[i].directory && !is_remote(rows[i].attributes) {
            sizes.entry(rows[i].size).or_default().push(i);
        }
    }
    let mut groups = Vec::new();
    for candidates in sizes.into_values() {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        if let [i] = candidates[..] {
            // A file symlink counts as unreadable even without a size match.
            if rows[i].attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
                && let Err(error) = candidate_data(&rows[i].path)
            {
                result.record_error(i, error);
            }
            continue;
        }
        let mut samples = HashMap::<_, Vec<_>>::new();
        for i in candidates {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let entry = &rows[i];
            match read_candidate(entry, |file| {
                sample(file, entry.size, stop).map_err(Into::into)
            }) {
                Ok(key) => samples.entry(key).or_default().push(i),
                Err(error) => result.record_error(i, error),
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
                        props::hash_file(file, stop, |_| true)?.ok_or(CandidateError::Unreadable)
                    }) {
                        Ok(key) => hashes.entry(key).or_default().push(i),
                        Err(error) => result.record_error(i, error),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::listing::{Raw, entry};
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_PINNED, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        FILE_ATTRIBUTE_UNPINNED, SetFileAttributesW,
    };

    #[test]
    fn both_modes_skip_remote_files_and_keep_available_sync_files() {
        let _ole = shell::Apartment::new().unwrap();
        let dir =
            std::env::temp_dir().join(format!("enyfile-duplicates-cloud-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let names = [
            "local.txt",
            "pinned.bin",
            "unpinned.bin",
            "offline.txt",
            "recall-open.txt",
            "recall-read.txt",
            "became-offline.txt",
            "offline-single.txt",
            "missing.txt",
        ];
        let mut rows: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let path = dir.join(name);
                let bytes: &[u8] = if matches!(i, 3 | 7) {
                    b"unique candidate size"
                } else {
                    b"same"
                };
                fs::write(&path, bytes).unwrap();
                let metadata = fs::metadata(path).unwrap();
                entry(
                    &dir,
                    Raw {
                        name: (*name).into(),
                        size: metadata.len(),
                        modified: metadata.modified().unwrap(),
                        attributes: metadata.file_attributes(),
                        directory: false,
                    },
                )
            })
            .collect();
        // These listing flags simulate provider states while keeping the files locally readable.
        rows[1].attributes |= FILE_ATTRIBUTE_PINNED.0 | FILE_ATTRIBUTE_REPARSE_POINT.0;
        rows[2].attributes |= FILE_ATTRIBUTE_UNPINNED.0 | FILE_ATTRIBUTE_REPARSE_POINT.0;
        rows[3].attributes |= FILE_ATTRIBUTE_OFFLINE.0;
        rows[4].attributes |= FILE_ATTRIBUTE_RECALL_ON_OPEN.0;
        rows[5].attributes |= FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0;
        for row in &rows[6..=7] {
            let wide: Vec<_> = row.path.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: wide is a NUL-terminated path to this test's own file.
            unsafe { SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_OFFLINE) }.unwrap();
        }
        fs::remove_file(&*rows[8].path).unwrap();
        rows[8].attributes |= FILE_ATTRIBUTE_REPARSE_POINT.0;
        for row in &rows[3..=7] {
            assert_eq!(
                read_candidate::<()>(row, |_| panic!("remote file reached content read")),
                Err(CandidateError::Remote)
            );
        }
        let stop = AtomicBool::new(false);
        let link = dir.join("link.txt");
        match std::os::windows::fs::symlink_file(&*rows[0].path, &link) {
            Ok(()) => {
                let mut linked = rows[0].clone();
                linked.path = Arc::new(link);
                linked.attributes |= FILE_ATTRIBUTE_REPARSE_POINT.0;
                let pair = [linked, rows[0].clone()];
                for exact in [false, true] {
                    for count in [1, 2] {
                        let result = find(&pair[..count], None, exact, &stop).unwrap();
                        assert_eq!(result.unreadable, 1);
                        assert_eq!(result.groups, 0);
                    }
                }
            }
            Err(e) if e.raw_os_error() == Some(1314) => {} // No symlink privilege.
            Err(e) => panic!("{e}"),
        }
        for exact in [false, true] {
            // A missing reparse point cannot be classified even when its size is unique.
            let single = find(&rows, Some(vec![8]), exact, &stop).unwrap();
            assert_eq!(single.unreadable, 1);
            let result = find(&rows, None, exact, &stop).unwrap();
            assert_eq!(result.groups, 1);
            assert_eq!(
                result.unreadable, 1,
                "only the missing candidate is unreadable"
            );
            let scan = Scan {
                snapshot: Weak::new(),
                pairs: None,
                stop: Arc::new(AtomicBool::new(false)),
                exact,
                result: Some(result),
            };
            for (i, row) in rows.iter().enumerate() {
                assert_eq!(
                    scan.mark(i, row),
                    match i {
                        0..=2 => "1",
                        3..=6 => EXCLUDED,
                        // Row 7 only shares its size with a row excluded at listing time.
                        _ => "",
                    },
                    "{}",
                    row.name
                );
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
