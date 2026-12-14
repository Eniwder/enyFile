use jiff::{ZonedDateTime, civil::Date};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::SystemTime,
};
use windows::{
    Win32::{Storage::FileSystem::*, UI::Shell::*},
    core::PCWSTR,
};

pub const REMOTE_CONTENT_ATTRIBUTES: u32 = FILE_ATTRIBUTE_OFFLINE.0
    | FILE_ATTRIBUTE_RECALL_ON_OPEN.0
    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0;

#[derive(Clone, Debug)]
pub struct Entry {
    pub path: Arc<PathBuf>,
    pub name: String,
    pub name_fold: String,
    /// Recursive search: the folder relative to the search root, e.g. "src\ui\"; empty otherwise.
    pub location: String,
    /// Display split: "name" + "ext" (folders and dot-files have no extension).
    pub stem: String,
    pub ext: String,
    pub size: u64,
    pub modified: SystemTime,
    pub attributes: u32,
    /// Windows' file type name, e.g. "JSON ソース ファイル".
    pub type_name: Arc<str>,
    pub directory: bool,
    pub wide_name: WideName,
    /// Icon of the kind (extension / folder), always available after `read`.
    pub type_icon: crate::icons::Key,
    /// Icon of this very file (exe, lnk, ...), filled in later; equals `type_icon` otherwise.
    pub icon: crate::icons::Key,
}
/// Cached UTF-16 sort key with a trailing NUL for StrCmpLogicalW.
#[derive(Clone, Debug)]
pub struct WideName(Vec<u16>);

impl WideName {
    pub fn new(units: impl Iterator<Item = u16>) -> Self {
        Self(units.chain(Some(0)).collect())
    }

    fn as_pcwstr(&self) -> PCWSTR {
        PCWSTR(self.0.as_ptr())
    }
}

impl Entry {
    pub fn hidden(&self) -> bool {
        self.attributes & 0x2 != 0
    }
}
/// Call on a thread with COM initialized (type names and icons come from the Shell).
pub fn read(
    path: &Path,
    show_hidden: bool,
    mut progress: impl FnMut(),
) -> Result<(PathBuf, Vec<Entry>, bool), String> {
    let canonical = fs::canonicalize(path).map_err(|e| e.to_string())?;
    progress();
    let Scan { rows, incomplete } =
        scan_dir(&canonical, show_hidden, false, &mut progress, || false)?
            .expect("ordinary listing cannot be cancelled");
    let rows = rows
        .into_iter()
        .map(|raw| {
            let row = entry(&canonical, raw);
            progress();
            row
        })
        .collect();
    Ok((canonical, rows, incomplete))
}
/// What a folder read gives for one entry, before the Shell is asked for its type and icon.
pub struct Raw {
    pub name: OsString,
    pub size: u64,
    pub modified: SystemTime,
    pub attributes: u32,
    pub directory: bool,
}
pub struct Scan {
    pub rows: Vec<Raw>,
    pub incomplete: bool,
}

/// Returns None on cancellation, discarding any rows collected so far.
pub fn scan_folder(
    dir: &Path,
    show_hidden: bool,
    strict: bool,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<Option<Scan>, String> {
    scan_dir(
        dir,
        show_hidden,
        strict,
        || {},
        || stop.load(std::sync::atomic::Ordering::Relaxed),
    )
}

fn scan_dir(
    dir: &Path,
    show_hidden: bool,
    strict: bool,
    mut progress: impl FnMut(),
    stopped: impl Fn() -> bool,
) -> Result<Option<Scan>, String> {
    if stopped() {
        return Ok(None);
    }
    let entries = fs::read_dir(dir);
    if stopped() {
        return Ok(None);
    }
    let entries = entries.map_err(|e| e.to_string())?;
    progress();
    scan_entries(entries, show_hidden, strict, stopped, |entry| {
        progress();
        (entry.file_name(), entry.metadata())
    })
}
fn scan_entries<T>(
    entries: impl Iterator<Item = io::Result<T>>,
    show_hidden: bool,
    strict: bool,
    stopped: impl Fn() -> bool,
    mut metadata: impl FnMut(T) -> (OsString, io::Result<fs::Metadata>),
) -> Result<Option<Scan>, String> {
    let mut scan = Scan {
        rows: Vec::new(),
        incomplete: false,
    };
    for entry in entries {
        if stopped() {
            return Ok(None);
        }
        let (name, meta) = metadata(entry.map_err(|e| e.to_string())?);
        if stopped() {
            return Ok(None);
        }
        let meta = match meta {
            Ok(meta) => meta,
            Err(e) if strict => return Err(e.to_string()),
            Err(e) => {
                // A vanished entry is no longer a search candidate.
                scan.incomplete |= e.kind() != io::ErrorKind::NotFound;
                continue;
            }
        };
        if !show_hidden && meta.file_attributes() & 0x2 != 0 {
            continue;
        }
        scan.rows.push(Raw {
            name,
            size: meta.len(),
            modified: meta.modified().unwrap_or(std::time::UNIX_EPOCH),
            attributes: meta.file_attributes(),
            directory: meta.is_dir(),
        });
    }
    Ok((!stopped()).then_some(scan))
}
/// The list entry for `raw` in `dir`. Call on a thread with COM initialized.
pub fn entry(dir: &Path, raw: Raw) -> Entry {
    let name = raw.name.to_string_lossy().into_owned();
    let wide_name = WideName::new(raw.name.encode_wide());
    let directory = raw.directory;
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 && !directory => {
            (name[..dot].to_string(), name[dot + 1..].to_string())
        }
        _ => (name.clone(), String::new()),
    };
    let type_icon = crate::icons::type_key(&ext, directory);
    crate::icons::ensure_type(&type_icon, directory);
    let path = Arc::new(dir.join(&raw.name));
    let icon = if !directory && crate::icons::per_file(&ext) {
        // A saved icon change must miss both the pixel cache and the UI image cache.
        crate::icons::Key::Path {
            path: path.clone(),
            version: Some((raw.modified, raw.size)),
        }
    } else if directory && crate::shell::is_junction(&path) {
        crate::icons::Key::Path {
            path: path.clone(),
            version: None,
        }
    } else {
        type_icon.clone()
    };
    Entry {
        path,
        icon,
        type_icon,
        name_fold: name.to_lowercase(),
        location: String::new(),
        type_name: type_name(&ext, directory),
        stem,
        ext,
        name,
        size: raw.size,
        modified: raw.modified,
        attributes: raw.attributes,
        directory,
        wide_name,
    }
}

/// Type names by extension, looked up once (by extension only, no disk access).
fn type_name(ext: &str, directory: bool) -> Arc<str> {
    type TypeNames = HashMap<(String, bool), Arc<str>>;
    static CACHE: OnceLock<Mutex<TypeNames>> = OnceLock::new();
    let key = (ext.to_lowercase(), directory);
    let cache = CACHE.get_or_init(Default::default);
    if let Some(name) = cache.lock().unwrap().get(&key) {
        return name.clone();
    }
    let probe: Vec<u16> = format!("x.{}", key.0)
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut info = SHFILEINFOW::default();
    let attributes = if directory {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    // SAFETY: probe is terminated and info has the ABI size supplied to SHGetFileInfoW.
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(probe.as_ptr()),
            attributes,
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES,
        )
    } != 0;
    let len = info.szTypeName.iter().position(|&c| c == 0).unwrap_or(0);
    let name: Arc<str> = if ok && len > 0 {
        String::from_utf16_lossy(&info.szTypeName[..len]).into()
    } else if directory {
        "ファイル フォルダー".into()
    } else {
        "ファイル".into()
    };
    cache.lock().unwrap().insert(key, name.clone());
    name
}

/// 3 significant digits like "20.4 MB", "566 KB", "1.36 KB"; plain bytes below 1000.
pub fn format_size(bytes: u64) -> String {
    if bytes < 1000 {
        return bytes.to_string();
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < 4 {
        value /= 1024.0;
        unit += 1;
    }
    let unit = ["", "KB", "MB", "GB", "TB"][unit];
    if value < 10.0 {
        format!("{value:.2} {unit}")
    } else if value < 100.0 {
        format!("{value:.1} {unit}")
    } else {
        format!("{value:.0} {unit}")
    }
}
/// ("今日" / "N 日以前" within a week / "YYYY-MM-DD", "HH:MM").
pub fn format_date(modified: SystemTime, today: Date) -> (String, String) {
    let Ok(local) = ZonedDateTime::try_from(modified) else {
        return ("—".into(), String::new());
    };
    let days = (today - local.date()).get_days();
    let date = match days {
        0 => "今日".to_string(),
        1..=6 => format!("{days}日以前"),
        _ => local.strftime("%Y-%m-%d").to_string(),
    };
    (date, local.strftime("%H:%M").to_string())
}
/// Archive, Read-only, Hidden, System; "_" when not set.
pub fn format_attributes(attributes: u32) -> String {
    [(0x20, 'A'), (0x1, 'R'), (0x2, 'H'), (0x4, 'S')]
        .iter()
        .map(|&(bit, c)| if attributes & bit != 0 { c } else { '_' })
        .collect()
}
/// Names as shown: characters that reorder or hide text become visible marks. With
/// U+202E (RLO), "invoice\u{202E}fdp.exe" would read as "invoiceexe.pdf".
/// Owned exactly when something was replaced.
pub fn visible(text: &str) -> std::borrow::Cow<'_, str> {
    fn mark(c: char) -> Option<&'static str> {
        Some(match c {
            '\u{061C}' => "ALM",
            '\u{200E}' => "LRM",
            '\u{200F}' => "RLM",
            '\u{202A}' => "LRE",
            '\u{202B}' => "RLE",
            '\u{202C}' => "PDF",
            '\u{202D}' => "LRO",
            '\u{202E}' => "RLO",
            '\u{2066}' => "LRI",
            '\u{2067}' => "RLI",
            '\u{2068}' => "FSI",
            '\u{2069}' => "PDI",
            _ => return None,
        })
    }
    // Zero-width joiners (U+200C / U+200D) stay: emoji and some scripts need them.
    let hidden = |c: char| {
        c.is_control()
            || mark(c).is_some()
            || matches!(
                c,
                '\u{200B}' | '\u{2028}' | '\u{2029}' | '\u{2060}' | '\u{FEFF}' | '\u{E0000}'
                    ..='\u{E007F}'
            )
    };
    if !text.chars().any(hidden) {
        return text.into();
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match mark(c) {
            Some(name) => out.push_str(&format!("[{name}]")),
            None if hidden(c) => out.push_str(&format!("[U+{:04X}]", c as u32)),
            None => out.push(c),
        }
    }
    out.into()
}

pub struct Volume {
    /// e.g. "D_SSD (D:)"
    pub label: String,
    pub free: u64,
}
/// Label and free space of the volume holding `dir`. Can be slow on network drives: worker only.
pub fn volume(dir: &Path) -> Option<Volume> {
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = [0u16; 512];
    // SAFETY: The path is NUL-terminated and root is writable with the slice capacity.
    unsafe { GetVolumePathNameW(PCWSTR(wide.as_ptr()), &mut root) }.ok()?;
    let mut free = 0u64;
    // SAFETY: Successful GetVolumePathNameW supplies a terminated root; free is writable for the call.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(root.as_ptr()), Some(&mut free), None, None) }.ok()?;
    let mut name = [0u16; 261];
    // SAFETY: The same terminated root remains live and the volume name buffer is passed as a mutable slice.
    let _ = unsafe {
        GetVolumeInformationW(
            PCWSTR(root.as_ptr()),
            Some(&mut name),
            None,
            None,
            None,
            None,
        )
    };
    let text = |w: &[u16]| {
        String::from_utf16_lossy(&w[..w.iter().position(|&c| c == 0).unwrap_or(w.len())])
    };
    let root = text(&root);
    let root = root.trim_start_matches(r"\\?\").trim_end_matches('\\');
    let name = text(&name);
    Some(Volume {
        label: if name.is_empty() {
            root.to_string()
        } else {
            format!("{name} ({root})")
        },
        free,
    })
}
#[derive(Clone, Debug, PartialEq)]
pub struct Drive {
    pub root: PathBuf,
    /// e.g. "C: C_SSD", "E: DVD RW ドライブ"
    pub name: String,
    pub free: u64,
    pub total: u64,
    pub icon: crate::icons::Key,
}
/// All drive letters with label and space. Slow for network or empty optical drives:
/// call on the drive thread only.
pub fn drives() -> Vec<Drive> {
    let mut buffer = [0u16; 512];
    // SAFETY: The slice supplies the output capacity in UTF-16 units.
    let len = unsafe { GetLogicalDriveStringsW(Some(&mut buffer)) } as usize;
    buffer[..len.min(buffer.len())]
        .split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(|root| {
            let root_text = String::from_utf16_lossy(root);
            let wide: Vec<u16> = root.iter().copied().chain(Some(0)).collect();
            let letter = root_text.trim_end_matches('\\').to_string();
            // The Shell's display name, e.g. "C_SSD (C:)" or "DVD RW ドライブ (E:)".
            let mut info = SHFILEINFOW::default();
            // SAFETY: The terminated root stays live and info matches the supplied struct size.
            unsafe {
                SHGetFileInfoW(
                    PCWSTR(wide.as_ptr()),
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    Some(&mut info),
                    std::mem::size_of::<SHFILEINFOW>() as u32,
                    SHGFI_DISPLAYNAME,
                )
            };
            let n = info.szDisplayName.iter().position(|&c| c == 0).unwrap_or(0);
            let display = String::from_utf16_lossy(&info.szDisplayName[..n]);
            let label = display
                .replace(&format!("({letter})"), "")
                .trim()
                .to_string();
            let (mut free, mut total) = (0u64, 0u64);
            // SAFETY: The terminated root is readable and both requested sizes have writable u64 storage.
            let _ = unsafe {
                GetDiskFreeSpaceExW(
                    PCWSTR(wide.as_ptr()),
                    Some(&mut free),
                    Some(&mut total),
                    None,
                )
            };
            let icon = crate::icons::Key::Shared(format!("<drive {letter}>").into());
            crate::icons::ensure_path(&icon, Path::new(&root_text));
            Drive {
                root: PathBuf::from(&root_text),
                name: if label.is_empty() {
                    letter.clone()
                } else {
                    format!("{letter} {label}")
                },
                free,
                total,
                icon,
            }
        })
        .collect()
}
/// Explorer's name order (natural, case ignored), folders first.
pub fn name_order(a: &Entry, b: &Entry) -> std::cmp::Ordering {
    b.directory.cmp(&a.directory).then_with(|| {
        // SAFETY: WideName owns terminated storage for the duration of this comparison.
        unsafe { StrCmpLogicalW(a.wide_name.as_pcwstr(), b.wide_name.as_pcwstr()) }.cmp(&0)
    })
}
pub fn sort(rows: &mut [Entry], column: usize, descending: bool) {
    rows.sort_by(|a, b| {
        let folders = b.directory.cmp(&a.directory);
        if !folders.is_eq() {
            return folders;
        }
        let name = || name_order(a, b).then_with(|| a.path.cmp(&b.path));
        let order = match column {
            1 => a.size.cmp(&b.size).then_with(name),
            2 => a.modified.cmp(&b.modified).then_with(name),
            3 => a
                .ext
                .to_lowercase()
                .cmp(&b.ext.to_lowercase())
                .then_with(name),
            _ => name(),
        };
        if descending { order.reverse() } else { order }
    });
}

/// Search / filter text: `*` and `?` wildcards, several patterns separated by ';'.
/// A pattern without wildcards matches anywhere in the name; case is ignored.
/// A pattern with `\` or `/` matches the path below the search root instead:
/// "src/*.rs" in any src folder, "\src\*.rs" in the one right under the root.
#[derive(Clone, Debug, PartialEq)]
pub struct Pattern(Vec<(Vec<char>, bool)>);
impl Pattern {
    pub fn new(text: &str) -> Option<Self> {
        let parts: Vec<(Vec<char>, bool)> = text
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| {
                let p = p.to_lowercase().replace('/', "\\");
                let p = if p.contains(['*', '?']) {
                    p
                } else {
                    format!("*{p}*")
                };
                let path = p.contains('\\');
                let p = if path && !p.starts_with(['*', '\\']) {
                    format!("*\\{p}")
                } else {
                    p
                };
                (p.chars().collect(), path)
            })
            .collect();
        (!parts.is_empty()).then_some(Self(parts))
    }
    /// `name_fold`: the lower-cased name (`Entry::name_fold`) of an entry right in the folder.
    pub fn matches(&self, name_fold: &str) -> bool {
        self.matches_in("", name_fold)
    }
    /// Like `matches`, with the entry's location for path patterns.
    pub fn matches_entry(&self, entry: &Entry) -> bool {
        self.matches_in(&entry.location.to_lowercase(), &entry.name_fold)
    }
    /// `location_fold`: the lower-cased folder below the search root ("src\ui\" or "").
    pub fn matches_in(&self, location_fold: &str, name_fold: &str) -> bool {
        let name: Vec<char> = name_fold.chars().collect();
        let mut path = None;
        self.0.iter().any(|(p, is_path)| {
            if !is_path {
                return wildcard(p, &name);
            }
            let path = path.get_or_insert_with(|| {
                format!("\\{location_fold}{name_fold}")
                    .chars()
                    .collect::<Vec<_>>()
            });
            wildcard(p, path)
        })
    }
}
/// Greedy matching that backtracks to the last `*` only, so it stays linear-ish.
fn wildcard(pattern: &[char], name: &[char]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => {
                p += 1;
                n += 1;
            }
            _ => match star {
                Some((sp, sn)) => {
                    p = sp + 1;
                    n = sn + 1;
                    star = Some((sp, sn + 1));
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// `all` + exceptions makes Ctrl+A independent of the number of directory entries.
#[derive(Clone, Default, Debug)]
pub struct Selection {
    pub all: bool,
    pub universe: Option<Arc<HashMap<Arc<PathBuf>, usize>>>,
    pub selected_count: usize,
    pub exceptions: HashSet<Arc<PathBuf>>,
    pub current: Option<usize>,
    pub anchor: Option<usize>,
    pub deferred: Option<usize>,
}
impl Selection {
    fn base(&self, path: &Arc<PathBuf>) -> bool {
        self.all && self.universe.as_ref().is_some_and(|u| u.contains_key(path))
    }
    pub fn contains(&self, path: &Arc<PathBuf>) -> bool {
        self.base(path) != self.exceptions.contains(path)
    }
    fn set(&mut self, path: Arc<PathBuf>, selected: bool) {
        let old = self.contains(&path);
        if old != selected {
            if selected {
                self.selected_count += 1;
            } else {
                self.selected_count = self.selected_count.saturating_sub(1);
            }
        }
        if selected != self.base(&path) {
            self.exceptions.insert(path);
        } else {
            self.exceptions.remove(&path);
        }
    }
    pub fn count(&self) -> usize {
        self.selected_count
    }
    pub fn restore_visible(&mut self, rows: &[Entry], positions: &HashMap<Arc<PathBuf>, usize>) {
        // Hidden additions drop out of the selection. Exclusions from the
        // Ctrl+A snapshot must survive as long as that snapshot does.
        self.exceptions.retain(|path| {
            positions.contains_key(path)
                || self
                    .universe
                    .as_ref()
                    .is_some_and(|all| all.contains_key(path))
        });
        self.deferred = None;
        self.selected_count = if self.all {
            rows.iter().filter(|e| self.contains(&e.path)).count()
        } else {
            self.exceptions.len()
        };
    }
    /// Keep the cursor actionable after refresh or removal clears the selection.
    pub fn select_current_if_empty(&mut self, rows: &[Entry]) {
        if self.count() == 0
            && let Some(index) = self.current.filter(|&i| i < rows.len())
        {
            self.set(rows[index].path.clone(), true);
            self.anchor = Some(index);
        }
    }
    pub fn clear(&mut self) {
        self.all = false;
        self.universe = None;
        self.selected_count = 0;
        self.exceptions.clear();
        self.deferred = None;
    }
    pub fn select_all(&mut self, universe: Arc<HashMap<Arc<PathBuf>, usize>>) {
        self.clear();
        self.all = true;
        self.selected_count = universe.len();
        self.universe = Some(universe);
    }
    /// Selects exactly `paths` (used after paste, like Explorer selecting the pasted items).
    pub fn only(paths: impl IntoIterator<Item = Arc<PathBuf>>) -> Self {
        let exceptions: HashSet<_> = paths.into_iter().collect();
        Self {
            selected_count: exceptions.len(),
            exceptions,
            ..Self::default()
        }
    }
    pub fn select(&mut self, rows: &[Entry], index: usize, ctrl: bool, shift: bool, mouse: bool) {
        if index >= rows.len() {
            return;
        }
        self.deferred = None;
        if mouse && !ctrl && !shift && self.contains(&rows[index].path) {
            self.deferred = Some(index);
            self.current = Some(index);
            return;
        }
        if shift {
            let anchor = self.anchor.unwrap_or(self.current.unwrap_or(index));
            if !ctrl {
                self.clear();
            }
            for row in &rows[anchor.min(index)..=anchor.max(index)] {
                self.set(row.path.clone(), true);
            }
            self.anchor = Some(anchor);
        } else if ctrl {
            if mouse {
                self.set(rows[index].path.clone(), !self.contains(&rows[index].path));
                self.anchor = Some(index);
            }
        } else {
            self.clear();
            self.set(rows[index].path.clone(), true);
            self.anchor = Some(index);
        }
        self.current = Some(index);
    }
    pub fn release(&mut self, rows: &[Entry]) {
        if let Some(index) = self.deferred.take() {
            self.select(rows, index, false, false, false);
        }
    }
    pub fn toggle_current(&mut self, rows: &[Entry]) {
        if let Some(i) = self.current {
            self.set(rows[i].path.clone(), !self.contains(&rows[i].path));
            self.anchor = Some(i);
        }
    }
    #[cfg(test)]
    pub fn remap(&mut self, old: &[Entry], new: &[Entry]) {
        let current = self.current.and_then(|i| old.get(i)).map(|e| &e.path);
        let anchor = self.anchor.and_then(|i| old.get(i)).map(|e| &e.path);
        self.current = current
            .and_then(|p| new.iter().position(|e| &e.path == p))
            .or_else(|| (!new.is_empty()).then_some(0));
        self.anchor = anchor.and_then(|p| new.iter().position(|e| &e.path == p));
        let positions = new
            .iter()
            .enumerate()
            .map(|(i, e)| (e.path.clone(), i))
            .collect();
        self.restore_visible(new, &positions);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn enumeration_failure_is_not_skipped_or_retried() {
        let mut calls = 0;
        let entries = std::iter::from_fn(|| {
            calls += 1;
            Some(Err::<(), _>(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "enumeration disconnected",
            )))
        });
        assert!(scan_entries(entries, false, false, || false, |_| unreachable!()).is_err());
        assert_eq!(calls, 1);
    }
    use super::*;

    #[test]
    fn partial_scan_keeps_rows_and_reports_metadata_failures() {
        let entry = || {
            Ok((
                OsString::from("visible"),
                fs::metadata(std::env::current_dir().unwrap()),
            ))
        };
        for (kind, incomplete) in [
            (io::ErrorKind::PermissionDenied, true),
            (io::ErrorKind::Other, true),
            (io::ErrorKind::NotFound, false),
        ] {
            let unavailable = || Ok((OsString::from("unavailable"), Err(kind.into())));
            let scan = scan_entries(
                [unavailable(), entry()].into_iter(),
                true,
                false,
                || false,
                std::convert::identity,
            )
            .unwrap()
            .unwrap();
            assert_eq!(scan.incomplete, incomplete);
            assert_eq!(scan.rows.len(), 1);
            assert_eq!(scan.rows[0].name, "visible");
            assert!(
                scan_entries(
                    [unavailable(), entry()].into_iter(),
                    true,
                    true,
                    || false,
                    std::convert::identity
                )
                .is_err()
            );
        }
    }

    #[test]
    fn stopped_enumeration_skips_metadata_and_ignores_enumeration_failure() {
        use std::cell::Cell;

        for entry in [Ok(()), Err(io::ErrorKind::PermissionDenied.into())] {
            let stopped = Cell::new(false);
            let entries = std::iter::once_with(|| {
                stopped.set(true);
                entry
            });
            let result = scan_entries(
                entries,
                true,
                true,
                || stopped.get(),
                |_| panic!("metadata must not be requested after cancellation"),
            );
            assert!(result.unwrap().is_none());
        }
    }

    #[test]
    fn stopped_scan_discards_rows_even_after_a_metadata_failure() {
        use std::cell::Cell;

        let metadata = fs::metadata(std::env::current_dir().unwrap()).unwrap();
        for strict in [false, true] {
            for fail in [false, true] {
                let calls = Cell::new(0);
                let entries = (0..3).map(Ok);
                let result = scan_entries(
                    entries,
                    true,
                    strict,
                    || calls.get() >= 2,
                    |_| {
                        calls.set(calls.get() + 1);
                        let meta = if fail && calls.get() == 2 {
                            Err(io::ErrorKind::PermissionDenied.into())
                        } else {
                            Ok(metadata.clone())
                        };
                        (OsString::from("entry"), meta)
                    },
                );
                assert!(result.unwrap().is_none());
                assert_eq!(calls.get(), 2);
            }
        }
    }

    fn rows() -> Vec<Entry> {
        (0..8)
            .map(|i| Entry {
                path: Arc::new(PathBuf::from(format!("C:/demo/{i}"))),
                name: i.to_string(),
                name_fold: i.to_string(),
                location: String::new(),
                stem: i.to_string(),
                ext: String::new(),
                size: i,
                modified: std::time::UNIX_EPOCH,
                attributes: 0,
                type_name: "".into(),
                type_icon: crate::icons::type_key("", false),
                icon: crate::icons::type_key("", false),
                directory: false,
                wide_name: WideName::new(std::iter::once(48 + i as u16)),
            })
            .collect()
    }
    #[test]
    fn explorer_selection_and_sort_identity() {
        let mut rows = rows();
        let mut s = Selection::default();
        s.select(&rows, 1, false, false, true);
        s.release(&rows);
        s.select(&rows, 3, true, false, true);
        s.release(&rows);
        assert_eq!(s.count(), 2);
        s.select(&rows, 1, false, false, true);
        assert_eq!(s.count(), 2); // pressing a selected row keeps the group until release
        s.release(&rows);
        assert_eq!(s.count(), 1);
        s.select(&rows, 3, true, false, true);
        s.select(&rows, 5, false, true, false);
        assert_eq!(s.count(), 3); // anchor was Ctrl+click at 3
        s.select(&rows, 7, true, false, false);
        assert_eq!(s.count(), 3); // Ctrl+arrow only moves focus
        s.toggle_current(&rows);
        assert_eq!(s.count(), 4);
        let old = rows.clone();
        sort(&mut rows, 0, true);
        s.remap(&old, &rows);
        assert_eq!(rows[s.current.unwrap()].name, "7");
        assert_eq!(s.count(), 4);
        s.select_all(Arc::new(
            rows.iter()
                .enumerate()
                .map(|(i, e)| (e.path.clone(), i))
                .collect(),
        ));
        s.select(&rows, 0, true, false, true);
        assert_eq!(s.count(), 7);
    }
    #[test]
    fn empty_selection_follows_cursor_after_removal() {
        let mut rows = rows();
        let mut selection = Selection::default();
        selection.select(&rows, 3, false, false, false);
        rows.remove(3);
        selection.clear();
        selection.select_current_if_empty(&rows);
        assert_eq!(selection.count(), 1);
        assert!(selection.contains(&rows[3].path));
        assert_eq!(rows[3].name, "4");
        assert_eq!(selection.anchor, Some(3));

        selection.select(&rows, 5, true, false, true);
        selection.current = Some(0);
        selection.select_current_if_empty(&rows);
        assert_eq!(selection.count(), 2);
        assert!(!selection.contains(&rows[0].path));

        selection.clear();
        selection.current = None;
        selection.select_current_if_empty(&[]);
        assert_eq!(selection.count(), 0);
    }
    #[test]
    fn display_formats() {
        assert_eq!(format_size(757), "757");
        assert_eq!(format_size(1393), "1.36 KB");
        assert_eq!(format_size(566 * 1024), "566 KB");
        assert_eq!(format_size(21_390_000), "20.4 MB");
        assert_eq!(format_attributes(0x20), "A___");
        assert_eq!(format_attributes(0x10), "____");
        let today = jiff::civil::date(2026, 10, 19);
        let at = |d| {
            let local = jiff::civil::datetime(2026, 10, d, 9, 5, 0, 0)
                .to_zoned_datetime(jiff::tz::TimeZone::system())
                .unwrap();
            SystemTime::try_from(local).unwrap()
        };
        assert_eq!(format_date(at(19), today), ("今日".into(), "09:05".into()));
        assert_eq!(format_date(at(15), today).0, "4日以前");
        assert_eq!(format_date(at(1), today).0, "2026-10-01");
    }
    #[test]
    fn wildcard_patterns() {
        let m = |p: &str, n: &str| Pattern::new(p).unwrap().matches(&n.to_lowercase());
        assert!(m("*.txt", "Readme.TXT"));
        assert!(!m("*.txt", "notes.txt.bak"));
        assert!(m("read", "README.md"));
        assert!(m("r?ad*", "readme.md"));
        assert!(!m("r?ad", "readme.md"));
        assert!(m("*.jpg; *.png", "a.png"));
        assert!(m("a*b*c", "aXXbYYbZc"));
        assert!(!m("a*b*c", "aXXbYY"));
        assert!(m("*", ""));
        assert!(Pattern::new(" ; ").is_none());
    }
    #[test]
    fn path_patterns() {
        let m = |p: &str, location: &str, name: &str| {
            let mut entry = rows()[0].clone();
            entry.location = location.into();
            entry.name_fold = name.to_lowercase();
            Pattern::new(p).unwrap().matches_entry(&entry)
        };
        assert!(m("src/*.rs", r"app\src\", "main.rs"));
        assert!(m(r"src\*.rs", r"src\", "main.rs"));
        assert!(!m("src/*.rs", r"app\", "src.rs"));
        assert!(m(r"\src\*.rs", r"src\", "main.rs"));
        assert!(!m(r"\src\*.rs", r"app\src\", "main.rs"));
        assert!(m("SRC/main", r"App\Src\", "Main.rs"));
        assert!(m("main", r"app\src\", "main.rs"));
        assert!(!m("app", r"app\src\", "main.rs"));
        assert!(m("/main.rs", "", "main.rs"));
        assert!(m("main; src/x", r"src\", "x.txt"));
    }
    #[test]
    fn select_all_does_not_select_later_files() {
        let mut rows = rows();
        let mut selection = Selection::default();
        selection.select_all(Arc::new(
            rows.iter()
                .enumerate()
                .map(|(i, e)| (e.path.clone(), i))
                .collect(),
        ));
        let mut added = rows[0].clone();
        added.path = Arc::new(PathBuf::from("C:/demo/new-file"));
        rows.push(added);
        assert!(!selection.contains(&rows[8].path));
        assert_eq!(selection.count(), 8);
        selection.select(&rows, 8, true, false, true);
        assert!(selection.contains(&rows[8].path));
        assert_eq!(selection.count(), 9);
        selection.select(&rows, 0, true, false, true);
        let filtered = &rows[1..8];
        selection.remap(&rows, filtered);
        assert_eq!(selection.count(), 7);
        selection.remap(filtered, &rows);
        assert_eq!(selection.count(), 7);
        assert!(!selection.contains(&rows[0].path));
        assert!(!selection.contains(&rows[8].path));
    }
    #[test]
    fn simplified_chinese_name_survives_directory_scan() {
        let stamp = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("enyfile-unicode-{}-{stamp}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("01高难度");
        fs::create_dir(&path).unwrap();
        let _ole = crate::shell::Apartment::new().unwrap();
        let mut progress = 0;
        let result = read(&dir, true, || progress += 1);
        fs::remove_dir(&path).unwrap();
        fs::remove_dir(&dir).unwrap();
        let (_, rows, incomplete) = result.unwrap();
        assert!(!incomplete);
        assert_eq!(progress, 4);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "01高难度");
        assert_eq!(visible(&rows[0].name), "01高难度");
    }
    #[test]
    fn hidden_characters_become_visible() {
        use std::borrow::Cow;
        assert!(matches!(visible("報告書 (2).pdf"), Cow::Borrowed(_)));
        assert!(matches!(visible("01高难度"), Cow::Borrowed("01高难度")));
        // Emoji sequences keep their joiner.
        assert!(matches!(visible("👨\u{200D}💻.txt"), Cow::Borrowed(_)));
        assert_eq!(visible("invoice\u{202E}fdp.exe"), "invoice[RLO]fdp.exe");
        assert_eq!(visible("a\u{2066}b\u{2069}"), "a[LRI]b[PDI]");
        assert_eq!(visible("tab\there"), "tab[U+0009]here");
        assert_eq!(visible("x\u{200B}y\u{E0041}"), "x[U+200B]y[U+E0041]");
    }
}
