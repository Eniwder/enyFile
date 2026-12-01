//! Ctrl+Alt+Shift+F: one walk of a folder tree kept in memory (names and attributes only,
//! about 100-150 bytes an item), so each change of the search text is matched again
//! without reading the disk. The walk starts when the search bar opens.
use crate::listing::{self, Entry, Pattern, Raw};
use std::{
    collections::VecDeque,
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT};

/// Matches of one query at most; a drive root can match millions of files.
pub const RESULT_LIMIT: usize = 100_000;
/// Items kept in memory at most. A bigger tree is not kept: each query walks the disk again.
pub const INDEX_LIMIT: usize = 1_000_000;
/// Results go to the UI a few times a second, the first ones at once.
const BATCH: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug)]
pub struct Completion {
    pub limited: bool,
    pub unreadable: usize,
}
pub enum Event {
    /// Matches of query `id`; Some(hit the result limit) once the query is complete.
    Found(u64, Vec<Entry>, Option<Completion>),
    /// The tree is bigger than the index limit: queries now walk the disk.
    Overflow,
}

type QueryControl = Arc<(Mutex<Option<(u64, Pattern)>>, Condvar)>;

/// The walk runs until the finder is dropped (another folder, search closed).
pub struct Finder {
    control: QueryControl,
    stop: Arc<AtomicBool>,
}
impl Finder {
    /// Reparse-point folders (junctions, symbolic links) are listed but entered only with
    /// `follow`, and then only when their target is outside the root and previously
    /// accepted link targets. Overlapping external trees can still have distinct paths.
    pub fn start(
        root: PathBuf,
        show_hidden: bool,
        follow: bool,
        limit: usize,
        send: impl Fn(Event) -> bool + Send + 'static,
    ) -> (Self, std::thread::JoinHandle<()>) {
        Self::spawn(
            root,
            show_hidden,
            follow,
            limit,
            send,
            #[cfg(test)]
            None,
        )
    }

    fn spawn(
        root: PathBuf,
        show_hidden: bool,
        follow: bool,
        limit: usize,
        send: impl Fn(Event) -> bool + Send + 'static,
        #[cfg(test)] before_wait: Option<Box<dyn FnOnce() + Send>>,
    ) -> (Self, std::thread::JoinHandle<()>) {
        let control = Arc::new((Mutex::new(None), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let walk = Walk {
            queue: VecDeque::from([root.clone()]),
            walked: Vec::new(),
            root,
            show_hidden,
            follow,
            limit,
            control: control.clone(),
            stop: stop.clone(),
            send: Box::new(send),
            dirs: Vec::new(),
            items: Vec::new(),
            overflow: false,
            unreadable: 0,
            query: None,
            #[cfg(test)]
            before_wait,
        };
        let worker = std::thread::spawn(move || walk.run());
        (Self { control, stop }, worker)
    }
    /// Replaces the query being answered; its results come as `Event::Found(id, ..)`.
    pub fn query(&self, id: u64, pattern: Pattern) {
        let (lock, cv) = &*self.control;
        *lock.lock().unwrap() = Some((id, pattern));
        cv.notify_one();
    }
    /// Set once the finder is dropped.
    pub fn stopped(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }
}
impl Drop for Finder {
    fn drop(&mut self) {
        let (lock, cv) = &*self.control;
        // Serialize the stop update with the worker's transition into Condvar::wait.
        let waiting = lock.lock().unwrap();
        self.stop.store(true, Ordering::Relaxed);
        drop(waiting);
        cv.notify_one();
    }
}

struct Dir {
    path: PathBuf,
    /// Relative to the root, e.g. "src\ui\", and lower-cased for matching.
    location: String,
    fold: String,
}
struct Item {
    dir: u32,
    directory: bool,
    attributes: u32,
    size: u64,
    modified: SystemTime,
    name: Box<OsStr>,
    fold: Box<str>,
}
struct Query {
    id: u64,
    pattern: Pattern,
    /// Items matched so far.
    pos: usize,
    count: usize,
    batch: Vec<Entry>,
    sent: Option<Instant>,
    done: bool,
}
impl Query {
    fn push(&mut self, entry: Entry) {
        self.batch.push(entry);
        self.count += 1;
    }
}
struct Walk {
    root: PathBuf,
    show_hidden: bool,
    follow: bool,
    limit: usize,
    control: QueryControl,
    stop: Arc<AtomicBool>,
    send: Box<dyn Fn(Event) -> bool + Send>,
    /// Breadth first, so shallow matches come first.
    queue: VecDeque<PathBuf>,
    walked: Vec<PathBuf>,
    dirs: Vec<Dir>,
    items: Vec<Item>,
    /// The tree outgrew `limit`: nothing is kept and each query walks again.
    overflow: bool,
    /// Folders that could not be read completely, reported on every query using this index.
    unreadable: usize,
    query: Option<Query>,
    #[cfg(test)]
    before_wait: Option<Box<dyn FnOnce() + Send>>,
}
impl Walk {
    /// Link targets are compared in canonical form (`\\?\`, long names), so the root that
    /// starts the walked list must be too, or a link back to it is entered once.
    fn canonical_root(&self) -> PathBuf {
        std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone())
    }
    fn run(mut self) {
        // File type names and icons come from the Shell, which needs COM on this thread.
        let _com = crate::shell::Apartment::new();
        self.walked = vec![self.canonical_root()];
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            // Release the lock before resetting the walk, which can access the disk.
            let query = self.control.0.lock().unwrap().take();
            if let Some((id, pattern)) = query {
                self.query = Some(Query {
                    id,
                    pattern,
                    pos: 0,
                    count: 0,
                    batch: Vec::new(),
                    sent: None,
                    done: false,
                });
                if self.overflow {
                    self.unreadable = 0;
                    self.queue = VecDeque::from([self.root.clone()]);
                    self.walked = vec![self.canonical_root()];
                }
            }
            let open = self.query.as_ref().is_some_and(|q| !q.done);
            let alive = if open
                && self
                    .query
                    .as_ref()
                    .is_some_and(|q| q.pos < self.items.len())
            {
                self.scan()
            } else if !self.queue.is_empty() && (open || !self.overflow) {
                let dir = self.queue.pop_front().unwrap();
                self.read(dir)
            } else if open {
                self.finish(false)
            } else {
                // Everything walked and answered: wait for the next query.
                let (lock, cv) = &*self.control;
                let waiting = lock.lock().unwrap();
                drop(
                    cv.wait_while(waiting, |q| {
                        let idle = q.is_none() && !self.stop.load(Ordering::Relaxed);
                        #[cfg(test)]
                        if idle && let Some(before_wait) = self.before_wait.take() {
                            before_wait();
                        }
                        idle
                    })
                    .unwrap(),
                );
                true
            };
            if !alive {
                return;
            }
        }
    }
    /// Matches the next part of the kept items against the query.
    fn scan(&mut self) -> bool {
        if self.stop.load(Ordering::Relaxed) {
            return false;
        }
        let Some(q) = self.query.as_mut() else {
            return true;
        };
        let end = (q.pos + 8192).min(self.items.len());
        for item in &self.items[q.pos..end] {
            let dir = &self.dirs[item.dir as usize];
            if q.pattern.matches_in(&dir.fold, &item.fold) {
                let raw = Raw {
                    name: item.name.to_os_string(),
                    size: item.size,
                    modified: item.modified,
                    attributes: item.attributes,
                    directory: item.directory,
                };
                q.push(located(listing::entry(&dir.path, raw), &dir.location));
                if q.count >= RESULT_LIMIT {
                    return self.finish(true);
                }
            }
        }
        q.pos = end;
        self.flush()
    }
    /// Reads one folder: kept for later queries, or matched right away past the limit.
    fn read(&mut self, dir: PathBuf) -> bool {
        // Keep readable entries even when some metadata is unavailable.
        let rows = match listing::scan_folder(&dir, self.show_hidden, false, &self.stop) {
            Ok(Some(scan)) => {
                self.unreadable += usize::from(scan.incomplete);
                scan.rows
            }
            Ok(None) => return false,
            Err(_) => {
                self.unreadable += 1;
                return true;
            }
        };
        if !self.queue_children(&dir, &rows, |path| std::fs::canonicalize(path)) {
            return false;
        }
        let location = match dir.strip_prefix(&self.root) {
            Ok(rel) if !rel.as_os_str().is_empty() => format!("{}\\", rel.display()),
            _ => String::new(),
        };
        let dir = Dir {
            fold: location.to_lowercase(),
            path: dir,
            location,
        };
        if !self.overflow && rows.len() > self.limit - self.items.len() && !self.give_up() {
            return false;
        }
        if self.overflow {
            let Some(q) = self.query.as_mut().filter(|q| !q.done) else {
                return true;
            };
            for raw in rows {
                if self.stop.load(Ordering::Relaxed) {
                    return false;
                }
                if q.pattern
                    .matches_in(&dir.fold, &raw.name.to_string_lossy().to_lowercase())
                {
                    q.push(located(listing::entry(&dir.path, raw), &dir.location));
                    if q.count >= RESULT_LIMIT {
                        return self.finish(true);
                    }
                }
            }
            return self.flush();
        }
        let index = self.dirs.len() as u32;
        self.dirs.push(dir);
        self.items.extend(rows.into_iter().map(|raw| Item {
            dir: index,
            directory: raw.directory,
            attributes: raw.attributes,
            size: raw.size,
            modified: raw.modified,
            fold: raw.name.to_string_lossy().to_lowercase().into_boxed_str(),
            name: raw.name.into_boxed_os_str(),
        }));
        true
    }
    fn queue_children(
        &mut self,
        dir: &Path,
        rows: &[Raw],
        mut resolve: impl FnMut(&Path) -> std::io::Result<PathBuf>,
    ) -> bool {
        for raw in rows {
            if self.stop.load(Ordering::Relaxed) {
                return false;
            }
            if raw.attributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
                continue;
            }
            let path = dir.join(&raw.name);
            if raw.attributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
                self.queue.push_back(path);
            } else if self.follow {
                let resolved = resolve(&path);
                if self.stop.load(Ordering::Relaxed) {
                    return false;
                }
                match resolved {
                    Ok(target) if !self.walked.iter().any(|w| target.starts_with(w)) => {
                        self.walked.push(target);
                        self.queue.push_back(path);
                    }
                    Ok(_) => {}
                    Err(_) => self.unreadable += 1,
                }
            }
        }
        !self.stop.load(Ordering::Relaxed)
    }
    /// Too many items to keep: the query being answered gets the kept ones first, then
    /// they are dropped and the walk goes on matching as it reads.
    fn give_up(&mut self) -> bool {
        while self
            .query
            .as_ref()
            .is_some_and(|q| !q.done && q.pos < self.items.len())
        {
            if !self.scan() {
                return false;
            }
        }
        self.overflow = true;
        self.items = Vec::new();
        self.dirs = Vec::new();
        (self.send)(Event::Overflow)
    }
    fn flush(&mut self) -> bool {
        let Some(q) = self.query.as_mut() else {
            return true;
        };
        if q.batch.is_empty() || q.sent.is_some_and(|t| t.elapsed() < BATCH) {
            return true;
        }
        q.sent = Some(Instant::now());
        let batch = std::mem::take(&mut q.batch);
        (self.send)(Event::Found(q.id, batch, None))
    }
    fn finish(&mut self, limited: bool) -> bool {
        let Some(q) = self.query.as_mut() else {
            return true;
        };
        q.done = true;
        let batch = std::mem::take(&mut q.batch);
        (self.send)(Event::Found(
            q.id,
            batch,
            Some(Completion {
                limited,
                unreadable: self.unreadable,
            }),
        ))
    }
}
/// Sorting by name then orders the results by relative path.
fn located(mut entry: Entry, location: &str) -> Entry {
    entry.wide_name = format!("{location}{}", entry.name)
        .encode_utf16()
        .chain(Some(0))
        .collect();
    entry.location = location.to_string();
    entry
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    struct Tree(PathBuf);
    impl Tree {
        fn new(tag: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("enyfile-finder-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for file in [
                r"top.rs",
                r"a\mid.rs",
                r"a\b\deep.rs",
                r"a\b\notes.txt",
                r"c\src\x.rs",
                r"src\y.rs",
            ] {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "").unwrap();
            }
            Self(root)
        }
    }
    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn start(root: &Path, limit: usize) -> (Finder, mpsc::Receiver<Event>) {
        let (tx, rx) = mpsc::channel();
        (
            Finder::start(root.to_path_buf(), false, false, limit, move |event| {
                tx.send(event).is_ok()
            })
            .0,
            rx,
        )
    }
    #[test]
    fn closing_during_wait_transition_stops_the_worker() {
        let tree = Tree::new("close-during-wait");
        let (waiting, at_wait) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let (closed, close_done) = mpsc::channel();
        let (worker, worker_done) = mpsc::channel::<()>();
        let (finder, _) = Finder::spawn(
            tree.0.clone(),
            false,
            false,
            INDEX_LIMIT,
            move |_| {
                let _ = &worker;
                true
            },
            Some(Box::new(move || {
                waiting.send(()).unwrap();
                resumed.recv().unwrap();
            })),
        );
        let timeout = Duration::from_secs(5);
        at_wait.recv_timeout(timeout).unwrap();
        let (closing, close_started) = mpsc::channel();
        let closer = std::thread::spawn(move || {
            closing.send(()).unwrap();
            drop(finder);
            closed.send(()).unwrap();
        });
        close_started.recv_timeout(timeout).unwrap();
        let early_close = close_done.recv_timeout(Duration::from_millis(100));
        resume.send(()).unwrap();
        assert_eq!(early_close, Err(mpsc::RecvTimeoutError::Timeout));
        closer.join().unwrap();
        assert_eq!(
            worker_done.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn stopping_during_link_resolution_does_not_queue_or_resolve_more_children() {
        let root = PathBuf::from(r"C:\search");
        let stop = Arc::new(AtomicBool::new(false));
        let mut walk = Walk {
            root: root.clone(),
            show_hidden: false,
            follow: true,
            limit: INDEX_LIMIT,
            control: Arc::new((Mutex::new(None), Condvar::new())),
            stop: stop.clone(),
            send: Box::new(|_| panic!("cancelled search emitted an event")),
            queue: VecDeque::new(),
            walked: vec![root.clone()],
            dirs: Vec::new(),
            items: Vec::new(),
            overflow: false,
            unreadable: 0,
            query: None,
            before_wait: None,
        };
        let rows = ["first", "second"].map(|name| Raw {
            name: name.into(),
            size: 0,
            modified: SystemTime::UNIX_EPOCH,
            attributes: FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0,
            directory: true,
        });
        let mut resolved = Vec::new();
        assert!(!walk.queue_children(&root, &rows, |path| {
            resolved.push(path.to_path_buf());
            stop.store(true, Ordering::Relaxed);
            Ok(PathBuf::from(r"C:\outside"))
        }));
        assert_eq!(resolved, [root.join("first")]);
        assert!(walk.queue.is_empty());
        assert_eq!(walk.walked, [root]);
        assert_eq!(walk.unreadable, 0);
    }

    #[test]
    fn only_failed_link_resolution_marks_cached_search_incomplete() {
        let tree = Tree::new("link-resolution");
        let target = tree.0.join("temporary-target");
        std::fs::create_dir(&target).unwrap();
        for (name, destination) in [("cycle", &tree.0), ("broken", &target)] {
            let output = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(tree.0.join(name))
                .arg(destination)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
        std::fs::remove_dir(&target).unwrap();
        for (follow, expected) in [(false, 0), (true, 1)] {
            let (tx, rx) = mpsc::channel();
            let (finder, worker) =
                Finder::start(tree.0.clone(), false, follow, INDEX_LIMIT, move |event| {
                    tx.send(event).is_ok()
                });
            for id in [1, 2] {
                finder.query(id, Pattern::new("*.rs").unwrap());
                loop {
                    if let Event::Found(answered, _, Some(done)) =
                        rx.recv_timeout(Duration::from_secs(10)).unwrap()
                    {
                        assert_eq!(answered, id);
                        assert_eq!(done.unreadable, expected);
                        break;
                    }
                }
            }
            drop(finder);
            worker.join().unwrap();
        }
        std::fs::remove_dir(tree.0.join("cycle")).unwrap();
        std::fs::remove_dir(tree.0.join("broken")).unwrap();
    }

    #[test]
    fn unreadable_walk_is_reported_on_later_cached_queries_too() {
        let tree = Tree::new("unreadable");
        let (finder, rx) = start(&tree.0.join("missing"), INDEX_LIMIT);
        for id in [1, 2] {
            finder.query(id, Pattern::new("*").unwrap());
            loop {
                if let Event::Found(i, batch, Some(done)) =
                    rx.recv_timeout(Duration::from_secs(10)).unwrap()
                {
                    assert_eq!(i, id);
                    assert!(batch.is_empty());
                    assert!(!done.limited);
                    assert_eq!(done.unreadable, 1);
                    break;
                }
            }
        }
    }
    /// The located names of query `id`, in the order they came, and whether the walk overflowed.
    fn answer(
        finder: &Finder,
        rx: &mpsc::Receiver<Event>,
        id: u64,
        text: &str,
    ) -> (Vec<String>, bool) {
        finder.query(id, Pattern::new(text).unwrap());
        let (mut found, mut overflow) = (Vec::new(), false);
        loop {
            match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                Event::Found(i, batch, done) if i == id => {
                    found.extend(
                        batch
                            .into_iter()
                            .map(|e| format!("{}{}", e.location, e.name)),
                    );
                    if done.is_some() {
                        return (found, overflow);
                    }
                }
                Event::Overflow => overflow = true,
                _ => {}
            }
        }
    }

    #[test]
    fn shallow_matches_come_first() {
        let tree = Tree::new("order");
        let (finder, rx) = start(&tree.0, INDEX_LIMIT);
        let (found, overflow) = answer(&finder, &rx, 1, "*.rs");
        assert_eq!(
            found,
            [
                r"top.rs",
                r"a\mid.rs",
                r"src\y.rs",
                r"a\b\deep.rs",
                r"c\src\x.rs"
            ]
        );
        assert!(!overflow);
    }
    #[test]
    fn path_patterns_match_below_the_root() {
        let tree = Tree::new("path");
        let (finder, rx) = start(&tree.0, INDEX_LIMIT);
        let (mut any, _) = answer(&finder, &rx, 1, "src/*.rs");
        any.sort();
        assert_eq!(any, [r"c\src\x.rs", r"src\y.rs"], "in any src folder");
        let (top, _) = answer(&finder, &rx, 2, r"\src\*.rs");
        assert_eq!(top, [r"src\y.rs"], "only the one right under the root");
    }
    #[test]
    fn later_queries_reuse_the_walk() {
        let tree = Tree::new("reuse");
        let (finder, rx) = start(&tree.0, INDEX_LIMIT);
        assert_eq!(answer(&finder, &rx, 1, "deep").0, [r"a\b\deep.rs"]);
        // Gone from the disk, still in the kept walk: proof that the second query did not read again.
        std::fs::remove_file(tree.0.join(r"a\b\notes.txt")).unwrap();
        assert_eq!(
            answer(&finder, &rx, 2, "NOTES").0,
            [r"a\b\notes.txt"],
            "case is ignored"
        );
        assert!(answer(&finder, &rx, 3, "nothing-like-this").0.is_empty());
    }
    #[test]
    fn past_the_index_limit_each_query_walks_again() {
        let tree = Tree::new("overflow");
        let deep = tree.0.join(r"a\b\deep.rs");
        // The root has four entries. Exercise switching before any rows are
        // indexed and switching after the index has reached the limit exactly.
        for limit in [3, 4] {
            std::fs::write(&deep, "").unwrap();
            let (finder, rx) = start(&tree.0, limit);
            let (found, overflow) = answer(&finder, &rx, 1, "*.rs");
            assert!(overflow);
            assert_eq!(
                found,
                [
                    r"top.rs",
                    r"a\mid.rs",
                    r"src\y.rs",
                    r"a\b\deep.rs",
                    r"c\src\x.rs"
                ]
            );
            std::fs::remove_file(&deep).unwrap();
            assert!(
                answer(&finder, &rx, 2, "deep").0.is_empty(),
                "the second query reads the disk again"
            );
        }
    }
}
