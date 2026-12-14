//! Alt+Enter: enyFile's own properties of one file or folder: times and attributes, where a
//! download came from (the Zone.Identifier stream browsers attach), alternate data streams
//! and the SHA-256. What comes from the file is only shown as text; no URL is opened.
//! A folder's size is added up on a worker without entering junctions and symbolic links.
//! SHA-256 is Windows' own (CNG, bcrypt.dll), so no hashing crate to keep up to date.
use super::*;
use crate::listing::REMOTE_CONTENT_ATTRIBUTES as REMOTE;
use std::{
    collections::VecDeque,
    io::Read,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::SystemTime,
};
use windows::{
    Win32::{
        Security::Cryptography::{
            BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptCreateHash, BCryptDestroyHash,
            BCryptFinishHash, BCryptHashData,
        },
        Storage::FileSystem::{
            FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard,
            GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
            WIN32_FIND_STREAM_DATA,
        },
    },
    core::PCWSTR,
};

/// Read on a worker thread: the item and its streams may sit on a slow drive.
pub struct Info {
    cached_sha256: Option<String>,
    pub directory: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    /// Of the item itself, not a link's target.
    pub attributes: u32,
    /// Version and hash reads follow links, so the target may require a download.
    remote_content: bool,
    pub link: Option<PathBuf>,
    /// File version from the version resource (exe, dll, ...), as Explorer's 詳細 tab shows it.
    pub version: Option<String>,
    pub zone: Option<Zone>,
    /// Alternate data streams: name (without ":$DATA") and size.
    pub streams: Vec<(String, u64)>,
}
/// The [ZoneTransfer] section of a Zone.Identifier stream.
#[derive(Debug, Default, PartialEq)]
pub struct Zone {
    pub id: Option<u32>,
    pub host: Option<String>,
    pub referrer: Option<String>,
}
/// A folder's tree, added up by `usage`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub size: u64,
    pub files: u64,
    pub folders: u64,
    /// Junctions, symbolic links and mount points: counted, not entered.
    pub links: u64,
    /// Folders that could not be listed (access denied, gone; never the top one, which fails
    /// the whole count) or only partly (an error midway, an entry without metadata).
    pub unreadable: u64,
}
pub enum Measuring {
    Progress(Usage),
    Done(Usage),
    Failed(String),
}
pub enum Hashing {
    Progress(u64, u64),
    Done(String, bool),
    Failed(String),
}

const ZONE_STREAM: &str = "Zone.Identifier";

fn content_is_remote(item: u32, target: u32) -> bool {
    (item | target) & REMOTE != 0
}

pub fn read(path: &Path) -> Result<Info, String> {
    let own = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    // Size and times of what a link points to, as opening it would see; the link's own when
    // the target is gone.
    let meta = std::fs::metadata(path).unwrap_or_else(|_| own.clone());
    let remote_content = content_is_remote(own.file_attributes(), meta.file_attributes());
    let link = own
        .file_type()
        .is_symlink()
        .then(|| std::fs::read_link(path).ok())
        .flatten();
    let streams = streams(path);
    let zone = streams
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(ZONE_STREAM))
        .then(|| zone(path))
        .flatten();
    Ok(Info {
        cached_sha256: None,
        directory: meta.is_dir(),
        size: meta.len(),
        modified: meta.modified().ok(),
        created: meta.created().ok(),
        attributes: own.file_attributes(),
        remote_content,
        link,
        // A cloud file would be downloaded just to look.
        version: (!meta.is_dir() && !remote_content)
            .then(|| version(path))
            .flatten(),
        zone,
        streams,
    })
}

/// Adds up the files below `root`; Ok(None) when cancelled. Folders that stand for another
/// name are counted in `links` and not entered: Explorer goes through them, which counts the
/// same data twice (or another drive, or loops). The directory listing carries each entry's
/// size and reparse tag (std reads both from the find data), so no file is opened.
/// `progress` gets the totals after each batch of entries and stops the work by returning false.
pub fn usage(
    root: &Path,
    cancel: &AtomicBool,
    progress: impl FnMut(&Usage) -> bool,
) -> Result<Option<Usage>, String> {
    usage_with_metadata(root, cancel, progress, std::fs::DirEntry::metadata)
}

fn usage_with_metadata(
    root: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(&Usage) -> bool,
    mut metadata: impl FnMut(&std::fs::DirEntry) -> std::io::Result<std::fs::Metadata>,
) -> Result<Option<Usage>, String> {
    const BATCH: usize = 512;
    let mut total = Usage::default();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if dir == root => return Err(e.to_string()),
            Err(_) => {
                total.unreadable += 1;
                continue;
            }
        };
        // An error midway keeps what was read, and the folder counts as unreadable. The listing
        // stops there: std's next call would only retry FindNextFileW, which may fail for good.
        let mut partial = false;
        for (n, entry) in entries.enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let Ok(entry) = entry else {
                partial = true;
                break;
            };
            // is_symlink: a reparse point with a name-surrogate tag (junction, symbolic link,
            // mount point), not a cloud placeholder, which holds real data.
            match metadata(&entry) {
                Ok(meta) if meta.file_type().is_symlink() => total.links += 1,
                Ok(meta) if meta.is_dir() => {
                    total.folders += 1;
                    pending.push(entry.path());
                }
                Ok(meta) => {
                    total.files += 1;
                    total.size += meta.len();
                }
                Err(_) => partial = true,
            }
            if (n + 1) % BATCH == 0 && (cancel.load(Ordering::Relaxed) || !progress(&total)) {
                return Ok(None);
            }
        }
        total.unreadable += u64::from(partial);
        if cancel.load(Ordering::Relaxed) || !progress(&total) {
            return Ok(None);
        }
    }
    Ok(Some(total))
}

fn version(path: &Path) -> Option<String> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: the API-sized buffer outlives the query and the returned interior pointer.
    // Verify non-null/length before copying VS_FIXEDFILEINFO; no borrowed pointer escapes.
    unsafe {
        let size = GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), None);
        if size == 0 {
            return None;
        }
        // u32s: VS_FIXEDFILEINFO inside the block is read in place.
        let mut block = vec![0u32; (size as usize).div_ceil(4)];
        GetFileVersionInfoW(PCWSTR(wide.as_ptr()), None, size, block.as_mut_ptr().cast()).ok()?;
        let mut fixed = std::ptr::null_mut();
        let mut len = 0;
        let root: Vec<u16> = "\\".encode_utf16().chain(Some(0)).collect();
        if !VerQueryValueW(
            block.as_ptr().cast(),
            PCWSTR(root.as_ptr()),
            &mut fixed,
            &mut len,
        )
        .as_bool()
            || fixed.is_null()
            || (len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
            || !fixed
                .addr()
                .checked_sub(block.as_ptr().addr())
                .is_some_and(|offset| {
                    offset <= size as usize
                        && size as usize - offset >= std::mem::size_of::<VS_FIXEDFILEINFO>()
                })
        {
            return None;
        }
        let f = std::ptr::read_unaligned(fixed as *const VS_FIXEDFILEINFO);
        let (ms, ls) = (f.dwFileVersionMS, f.dwFileVersionLS);
        Some(format!(
            "{}.{}.{}.{}",
            ms >> 16,
            ms & 0xFFFF,
            ls >> 16,
            ls & 0xFFFF
        ))
    }
}

fn streams(path: &Path) -> Vec<(String, u64)> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut data = WIN32_FIND_STREAM_DATA::default();
    let mut found = Vec::new();
    // Fails with ERROR_HANDLE_EOF when there is no stream at all (most folders).
    // SAFETY: wide is terminated and data has the writable WIN32_FIND_STREAM_DATA layout requested by the info level.
    let Ok(handle) = (unsafe {
        FindFirstStreamW(
            PCWSTR(wide.as_ptr()),
            FindStreamInfoStandard,
            &mut data as *mut _ as *mut _,
            None,
        )
    }) else {
        return found;
    };
    loop {
        let len = data
            .cStreamName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cStreamName.len());
        let full = String::from_utf16_lossy(&data.cStreamName[..len]);
        // ":name:$DATA"; the unnamed main stream is "::$DATA".
        let name = full.strip_prefix(':').unwrap_or(&full);
        let name = name.strip_suffix(":$DATA").unwrap_or(name);
        if !name.is_empty() {
            found.push((name.to_string(), data.StreamSize.max(0) as u64));
        }
        // SAFETY: The search is still open and data matches the layout used to open it.
        if unsafe { FindNextStreamW(handle, &mut data as *mut _ as *mut _) }.is_err() {
            break;
        }
    }
    // SAFETY: This function owns the successful stream search handle and no further calls use it.
    let _ = unsafe { FindClose(handle) };
    found
}

fn zone(path: &Path) -> Option<Zone> {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":");
    stream.push(ZONE_STREAM);
    // Anyone can write this stream: read a bounded amount.
    let mut bytes = Vec::new();
    std::fs::File::open(PathBuf::from(stream))
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(parse_zone(&bytes))
}

pub fn parse_zone(bytes: &[u8]) -> Zone {
    let text = match bytes {
        [0xFF, 0xFE, rest @ ..] => String::from_utf16_lossy(
            &rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect::<Vec<_>>(),
        ),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    };
    let mut zone = Zone::default();
    let mut section = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            section = line.eq_ignore_ascii_case("[ZoneTransfer]");
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|_| section) else {
            continue;
        };
        let value = value.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "zoneid" => zone.id = value.parse().ok(),
            "hosturl" if !value.is_empty() => zone.host = Some(value.to_string()),
            "referrerurl" if !value.is_empty() => zone.referrer = Some(value.to_string()),
            _ => {}
        }
    }
    zone
}

fn zone_name(id: u32) -> String {
    let name = match id {
        0 => "ローカル コンピューター",
        1 => "ローカル イントラネット",
        2 => "信頼済みサイト",
        3 => "インターネット",
        4 => "制限付きサイト",
        _ => "不明",
    };
    format!("{name} ({id})")
}

struct Hash(BCRYPT_HASH_HANDLE);
impl Drop for Hash {
    fn drop(&mut self) {
        // SAFETY: Hash owns the successful BCryptCreateHash handle and destroys it exactly once.
        let _ = unsafe { BCryptDestroyHash(self.0) };
    }
}
fn check(status: windows::Win32::Foundation::NTSTATUS) -> std::io::Result<()> {
    if status.0 < 0 {
        Err(std::io::Error::other(format!(
            "CNG エラー 0x{:08X}",
            status.0 as u32
        )))
    } else {
        Ok(())
    }
}
/// SHA-256 of the file as lowercase hex; Ok(None) when cancelled. `progress` gets the bytes
/// read so far after each chunk and stops the work by returning false.
#[cfg(test)]
fn sha256(
    path: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64) -> bool,
) -> Result<Option<String>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    hash_file(&mut open_hash_file(path)?, cancel, &mut progress).map_err(|e| e.to_string())
}

fn open_hash_file(path: &Path) -> Result<std::fs::File, String> {
    const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
        .open(path)
        .map_err(|e| e.to_string())
}

pub(super) fn hash_file(
    file: &mut std::fs::File,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64) -> bool,
) -> std::io::Result<Option<String>> {
    let mut handle = BCRYPT_HASH_HANDLE::default();
    // SAFETY: The SHA-256 pseudo-handle is valid and the output slot is writable; CNG allocates the hash object.
    check(unsafe { BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &mut handle, None, None, 0) })?;
    let hash = Hash(handle);
    let mut buffer = vec![0u8; 1 << 20];
    let mut done = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let n = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        // SAFETY: The owned hash remains valid and the slice provides the buffer length.
        check(unsafe { BCryptHashData(hash.0, &buffer[..n], 0) })?;
        done += n as u64;
        if !progress(done) {
            return Ok(None);
        }
    }
    let mut digest = [0u8; 32];
    // SAFETY: SHA-256 needs precisely 32 bytes of writable digest storage.
    check(unsafe { BCryptFinishHash(hash.0, &mut digest, 0) })?;
    Ok(Some(digest.iter().map(|b| format!("{b:02x}")).collect()))
}

/// The open properties dialog.
pub(super) struct Props {
    id: u64,
    pane: usize,
    path: PathBuf,
    kind: String,
    info: Option<Result<Info, String>>,
    hash: HashState,
    usage: UsageState,
    cancel: Arc<AtomicBool>,
}
enum HashState {
    /// Folders, or not read yet.
    None,
    /// The data is in the cloud: hashing would download it, so it waits for H.
    Waiting,
    Running(u64, u64),
    Done(String, bool),
    Failed(String),
}

#[derive(Clone, PartialEq, Eq)]
struct ShaStamp {
    identity: crate::pathid::Ident,
    size: u64,
    written: i64,
    changed: i64,
}

impl ShaStamp {
    fn read(file: &std::fs::File) -> Option<Self> {
        use windows::Win32::{Foundation::HANDLE, Storage::FileSystem::*};
        let identity = crate::pathid::ident_for_file(file)?;
        let mut basic = FILE_BASIC_INFO::default();
        // SAFETY: the file owns the handle and the output matches FileBasicInfo.
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(file.as_raw_handle()),
                FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        }
        .ok()?;
        let metadata = file.metadata().ok()?;
        (metadata.is_file() && basic.ChangeTime != 0).then_some(Self {
            identity,
            size: metadata.len(),
            written: basic.LastWriteTime,
            changed: basic.ChangeTime,
        })
    }

    fn at_path(path: &Path) -> Option<Self> {
        use windows::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_NO_RECALL, FILE_READ_ATTRIBUTES};
        Self::read(
            &std::fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES.0)
                .custom_flags(FILE_FLAG_OPEN_NO_RECALL.0)
                .open(path)
                .ok()?,
        )
    }
}

#[derive(Default)]
struct ShaCache(VecDeque<ShaEntry>);

struct ShaEntry {
    path: PathBuf,
    stamp: ShaStamp,
    request: u64,
    hex: String,
}

impl ShaCache {
    fn get(&mut self, path: &Path, stamp: &ShaStamp) -> Option<String> {
        let index = self
            .0
            .iter()
            .position(|entry| entry.path == path && &entry.stamp == stamp)?;
        let entry = self.0.remove(index)?;
        let hex = entry.hex.clone();
        self.0.push_back(entry);
        Some(hex)
    }

    fn insert(&mut self, entry: ShaEntry) {
        if let Some(index) = self.0.iter().position(|old| old.path == entry.path) {
            if self.0[index].request > entry.request {
                return;
            }
            self.0.remove(index);
        }
        if self.0.len() == 100 {
            self.0.pop_front();
        }
        self.0.push_back(entry);
    }
}

fn sha_cache() -> &'static Mutex<ShaCache> {
    static CACHE: OnceLock<Mutex<ShaCache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

fn cached_sha256(
    cache: &Mutex<ShaCache>,
    path: &Path,
    force: bool,
    cancel: &AtomicBool,
    progress: impl FnMut(u64) -> bool,
) -> Result<Option<(String, bool)>, String> {
    static REQUESTS: AtomicU64 = AtomicU64::new(0);
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let request = REQUESTS.fetch_add(1, Ordering::Relaxed);
    let mut file = open_hash_file(path)?;
    let before = ShaStamp::read(&file);
    if !force
        && let Some(stamp) = &before
        && let Some(hex) = cache.lock().unwrap().get(path, stamp)
    {
        return Ok(Some((hex, true)));
    }
    let Some(hex) = hash_file(&mut file, cancel, progress).map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if let Some(stamp) = before {
        if ShaStamp::read(&file).as_ref() != Some(&stamp)
            || ShaStamp::at_path(path).as_ref() != Some(&stamp)
        {
            return Err("計算中にファイルが変更されたか、確認できなくなりました".into());
        }
        let mut cache = cache.lock().unwrap();
        if !cancel.load(Ordering::Relaxed) {
            cache.insert(ShaEntry {
                path: path.to_owned(),
                stamp,
                request,
                hex: hex.clone(),
            });
        }
    }
    Ok((!cancel.load(Ordering::Relaxed)).then_some((hex, false)))
}

enum UsageState {
    /// Files, or not read yet.
    None,
    Running(Usage),
    Done(Usage),
    Failed(String),
}

fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}
/// `format_size` leaves small sizes without a unit (the list's size column).
fn bytes(n: u64) -> String {
    if n < 1000 {
        format!("{n} Byte")
    } else {
        listing::format_size(n)
    }
}
fn time(t: Option<SystemTime>) -> String {
    t.and_then(|t| jiff::ZonedDateTime::try_from(t).ok())
        .map_or_else(
            || "—".into(),
            |local| local.strftime("%Y/%m/%d %H:%M:%S").to_string(),
        )
}
fn attribute_names(attributes: u32) -> String {
    let names: Vec<&str> = [
        (0x1, "読み取り専用"),
        (0x2, "隠し"),
        (0x4, "システム"),
        (0x20, "アーカイブ"),
        (0x100, "一時"),
        (0x400, "再解析ポイント"),
        (0x800, "圧縮"),
        (0x4000, "暗号化"),
        (REMOTE, "クラウド上"),
    ]
    .iter()
    .filter(|&&(bit, _)| attributes & bit != 0)
    .map(|&(_, name)| name)
    .collect();
    if names.is_empty() {
        "なし".into()
    } else {
        names.join("、")
    }
}
/// URLs and stream names come from whoever wrote the file: cut long ones short.
fn text(value: &str) -> String {
    const MAX: usize = 600;
    let value = listing::visible(value);
    match value.char_indices().nth(MAX) {
        Some((at, _)) => format!("{}…", &value[..at]),
        None => value.into_owned(),
    }
}
fn row(label: &str, value: impl Into<String>) -> PropRow {
    PropRow {
        label: label.into(),
        value: value.into().into(),
        ..PropRow::default()
    }
}
fn heading(label: &str) -> PropRow {
    PropRow {
        label: label.into(),
        heading: true,
        ..PropRow::default()
    }
}

const MAX_PROPS_WORKERS: usize = 2;

#[derive(Default)]
pub(super) struct PropsWorkers {
    running: Vec<std::thread::JoinHandle<()>>,
    pending: Option<Box<dyn FnOnce() + Send>>,
}

impl PropsWorkers {
    fn submit(&mut self, job: impl FnOnce() + Send + 'static) {
        self.pending = Some(Box::new(job));
        self.start_waiting();
    }

    pub(super) fn start_waiting(&mut self) {
        if self.pending.is_none() {
            return;
        }
        // Keep cancelled workers in the count until synchronous I/O returns.
        self.running.retain(|worker| !worker.is_finished());
        if self.running.len() < MAX_PROPS_WORKERS
            && let Some(job) = self.pending.take()
        {
            self.running.push(std::thread::spawn(job));
        }
    }

    fn discard_pending(&mut self) {
        self.pending = None;
    }
}

impl Controller {
    /// Alt+Enter on one file or folder. Several items, a drive or "..": Windows' properties.
    pub(super) fn open_props(&mut self, p: usize) -> bool {
        let items = self.targets(p);
        let [path] = items.as_slice() else {
            return false;
        };
        let data = self.data(p);
        let Some(&index) = data.positions.get(path) else {
            return false;
        };
        let entry = &data.rows[index];
        self.close_props();
        self.props_opened += 1;
        let id = self.props_opened;
        let cancel = Arc::new(AtomicBool::new(false));
        self.props = Some(Props {
            id,
            pane: p,
            path: path.clone(),
            kind: entry.type_name.to_string(),
            info: None,
            hash: HashState::None,
            usage: UsageState::None,
            cancel: cancel.clone(),
        });
        let path = path.clone();
        self.props_workers.submit(move || {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let mut info = read(&path);
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let directory = matches!(&info, Ok(info) if info.directory);
            if let Ok(info) = &mut info
                && !info.directory
            {
                info.cached_sha256 = ShaStamp::at_path(&path)
                    .and_then(|stamp| sha_cache().lock().unwrap().get(&path, &stamp));
            }
            let start = match &info {
                Ok(info)
                    if !info.directory && !info.remote_content && info.cached_sha256.is_none() =>
                {
                    Some(info.size)
                }
                _ => None,
            };
            if !post(Reply::Props(id, info)) {
                return;
            }
            if directory {
                usage_job(id, &path, &cancel);
            } else if let Some(total) = start {
                hash_job(id, &path, total, &cancel, false);
            }
        });
        // Shown once the item is read, at its full height (not growing as it fills in);
        // a slow drive gets it after a moment anyway.
        slint::Timer::single_shot(Duration::from_millis(200), move || {
            if let Some(c) = CONTROLLER.with(|c| c.borrow().clone()) {
                c.borrow().props_show(id);
            }
        });
        if let Some(ui) = self.ui.upgrade() {
            let name = entry.path.file_name().map_or_else(
                || visible_path(&entry.path),
                |n| listing::visible(&n.to_string_lossy()).into_owned(),
            );
            ui.set_props_name(name.into());
            ui.set_props_folder(
                entry
                    .path
                    .parent()
                    .map(visible_path)
                    .unwrap_or_default()
                    .into(),
            );
        }
        self.props_rows();
        true
    }
    fn props_show(&self, id: u64) {
        if self.props.as_ref().is_none_or(|p| p.id != id) {
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        if !ui.get_props_open() {
            ui.set_props_open(true);
            ui.invoke_focus_props();
            self.apply_opacity();
        }
    }
    /// Stop work during session shutdown without changing focus or window opacity.
    pub(super) fn stop_props(&mut self) {
        self.props_workers.discard_pending();
        if let Some(props) = self.props.take() {
            props.cancel.store(true, Ordering::Relaxed);
        }
    }
    pub(super) fn close_props(&mut self) {
        let Some(pane) = self.props.as_ref().map(|props| props.pane) else {
            return;
        };
        self.stop_props();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_props_open(false);
            ui.invoke_focus_pane(pane as i32);
        }
        self.apply_opacity();
    }
    pub(super) fn props_info(&mut self, id: u64, info: Result<Info, String>) {
        let Some(props) = self.props.as_mut().filter(|p| p.id == id) else {
            return;
        };
        props.hash = match &info {
            Ok(info) if info.directory => HashState::None,
            Ok(info) if let Some(hex) = &info.cached_sha256 => HashState::Done(hex.clone(), true),
            Ok(info) if info.remote_content => HashState::Waiting,
            Ok(info) => HashState::Running(0, info.size),
            Err(_) => HashState::None,
        };
        if matches!(&info, Ok(info) if info.directory) {
            props.usage = UsageState::Running(Usage::default());
        }
        props.info = Some(info);
        self.props_rows();
        self.props_show(id);
    }
    pub(super) fn props_hash(&mut self, id: u64, hashing: Hashing) {
        let Some(props) = self.props.as_mut().filter(|p| p.id == id) else {
            return;
        };
        props.hash = match hashing {
            Hashing::Progress(done, total) => HashState::Running(done, total),
            Hashing::Done(hex, cached) => HashState::Done(hex, cached),
            Hashing::Failed(e) => HashState::Failed(e),
        };
        self.props_rows();
    }
    pub(super) fn props_usage(&mut self, id: u64, measuring: Measuring) {
        let Some(props) = self.props.as_mut().filter(|p| p.id == id) else {
            return;
        };
        props.usage = match measuring {
            Measuring::Progress(usage) => UsageState::Running(usage),
            Measuring::Done(usage) => UsageState::Done(usage),
            Measuring::Failed(e) => UsageState::Failed(e),
        };
        self.props_rows();
    }
    /// H: start the hash of a cloud file, or copy a finished one.
    pub(super) fn props_hash_key(&mut self, recalculate: bool) {
        let Some(props) = self.props.as_mut() else {
            return;
        };
        match &props.hash {
            HashState::Waiting => self.props_recalculate(),
            HashState::Done(..) | HashState::Failed(_) if recalculate => self.props_recalculate(),
            HashState::Done(hex, _) => {
                let hex = hex.clone();
                self.clipboard_text(&hex, "SHA-256 をコピーしました");
            }
            _ => {}
        }
    }
    fn props_recalculate(&mut self) {
        let props = self.props.as_mut().unwrap();
        let size = props
            .info
            .as_ref()
            .and_then(|info| info.as_ref().ok())
            .map_or(0, |info| info.size);
        props.hash = HashState::Running(0, size);
        let (id, path, cancel) = (props.id, props.path.clone(), props.cancel.clone());
        self.props_workers
            .submit(move || hash_job(id, &path, size, &cancel, true));
        self.props_rows();
    }

    pub(super) fn props_copy_path(&self) {
        let Some(props) = &self.props else { return };
        self.clipboard_text(&pathinput::display(&props.path), "パスをコピーしました");
    }
    /// C: everything shown, as "label<TAB>value" lines.
    pub(super) fn props_copy(&mut self) {
        let Some(props) = &self.props else { return };
        let mut lines = vec![format!("パス\t{}", pathinput::display(&props.path))];
        for row in self.props_list() {
            if row.heading {
                lines.push(String::new());
                lines.push(row.label.to_string());
            } else {
                lines.push(format!("{}\t{}", row.label, row.value));
            }
        }
        self.clipboard_text(&lines.join("\r\n"), "プロパティをコピーしました");
    }
    /// W: Windows' own properties of the same item.
    pub(super) fn props_windows(&mut self) {
        let Some(props) = &self.props else { return };
        let (p, path) = (props.pane, props.path.clone());
        self.close_props();
        self.show_menu(
            p,
            ctxmenu::Target::Items(vec![path]),
            false,
            Some("properties"),
        );
    }
    fn props_list(&self) -> Vec<PropRow> {
        let Some(props) = &self.props else {
            return Vec::new();
        };
        let mut rows = vec![row("種類", props.kind.clone())];
        let info = match &props.info {
            None => {
                rows.push(row("", "読み込み中…"));
                return rows;
            }
            Some(Err(e)) => {
                rows.push(row("エラー", e.clone()));
                return rows;
            }
            Some(Ok(info)) => info,
        };
        if !info.directory {
            rows.push(row("サイズ", bytes(info.size)));
        }
        match &props.usage {
            UsageState::None => {}
            UsageState::Running(u) => {
                let dim = |label: &str, value: String| PropRow {
                    dim: true,
                    ..row(label, value)
                };
                rows.push(dim("サイズ", format!("計算中… {}", bytes(u.size))));
                rows.push(dim(
                    "内容",
                    format!(
                        "ファイル{}、フォルダー{}",
                        grouped(u.files),
                        grouped(u.folders)
                    ),
                ));
            }
            UsageState::Done(u) => {
                rows.push(row("サイズ", bytes(u.size)));
                rows.push(row(
                    "内容",
                    format!(
                        "ファイル{}、フォルダー{}",
                        grouped(u.files),
                        grouped(u.folders)
                    ),
                ));
                let mut skipped = Vec::new();
                if u.links > 0 {
                    skipped.push(format!("リンク{}件", grouped(u.links)));
                }
                if u.unreadable > 0 {
                    skipped.push(format!("読めないフォルダー{}件", grouped(u.unreadable)));
                }
                if !skipped.is_empty() {
                    rows.push(row("集計外", skipped.join("、")));
                }
            }
            UsageState::Failed(e) => rows.push(PropRow {
                dim: true,
                ..row("サイズ", format!("計算できません: {e}"))
            }),
        }
        rows.push(row("更新日時", time(info.modified)));
        rows.push(row("作成日時", time(info.created)));
        rows.push(row("属性", attribute_names(info.attributes)));
        if let Some(link) = &info.link {
            rows.push(row("リンク先", visible_path(link)));
        }
        if let Some(version) = &info.version {
            rows.push(row("バージョン", version.clone()));
        }
        if let Some(zone) = &info.zone {
            rows.push(heading("ダウンロード情報"));
            rows.push(row(
                "取得元",
                zone.host.as_deref().map_or_else(|| "記録なし".into(), text),
            ));
            if let Some(referrer) = &zone.referrer {
                rows.push(row("参照元", text(referrer)));
            }
            rows.push(row(
                "ゾーン",
                zone.id.map_or_else(|| "記録なし".into(), zone_name),
            ));
        }
        rows.push(heading("詳細情報"));
        let sha = match &props.hash {
            HashState::None => None,
            HashState::Waiting => Some((
                "クラウド上のファイルです。H で計算（ダウンロードされます）".to_string(),
                false,
            )),
            HashState::Running(done, total) => {
                let percent = if *total == 0 { 0 } else { done * 100 / total };
                Some((
                    format!("計算中… {percent}%（{} / {}）", bytes(*done), bytes(*total)),
                    false,
                ))
            }
            HashState::Done(hex, _) => Some((hex.clone(), true)),
            HashState::Failed(e) => Some((format!("計算できません: {e}"), false)),
        };
        if let Some((value, finished)) = sha {
            rows.push(PropRow {
                mono: finished,
                dim: !finished,
                ..row(
                    if matches!(props.hash, HashState::Done(_, true)) {
                        "SHA-256（キャッシュ）"
                    } else {
                        "SHA-256"
                    },
                    value,
                )
            });
        }
        let streams: Vec<String> = info
            .streams
            .iter()
            .map(|(name, size)| format!("{}（{}）", text(name), bytes(*size)))
            .collect();
        rows.push(row(
            "ADS",
            if streams.is_empty() {
                "なし".into()
            } else {
                streams.join("、")
            },
        ));
        rows
    }
    fn props_rows(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let hash = match self.props.as_ref().map(|p| &p.hash) {
            Some(HashState::Waiting) => 1,
            Some(HashState::Done(..)) => 2,
            _ => 0,
        };
        ui.set_props_hash(hash);
        ui.set_props_rows(ModelRc::new(slint::VecModel::from(self.props_list())));
    }
}

fn visible_path(path: &Path) -> String {
    listing::visible(&pathinput::display(path)).into_owned()
}

/// Reports progress at most every 100 ms; stops when cancelled or the app is gone.
fn hash_job(id: u64, path: &Path, total: u64, cancel: &AtomicBool, force: bool) {
    let mut last = Instant::now();
    let result = cached_sha256(sha_cache(), path, force, cancel, |done| {
        if last.elapsed() < Duration::from_millis(100) {
            return true;
        }
        last = Instant::now();
        // The dialog is closed or replaced: the UI drops it, but there is no use going on.
        !cancel.load(Ordering::Relaxed) && post(Reply::Hash(id, Hashing::Progress(done, total)))
    });
    let hashing = match result {
        Ok(Some((hex, cached))) => Hashing::Done(hex, cached),
        Ok(None) => return,
        Err(e) => Hashing::Failed(e),
    };
    post(Reply::Hash(id, hashing));
}

/// Like `hash_job`, for a folder's size.
fn usage_job(id: u64, path: &Path, cancel: &AtomicBool) {
    let mut last = Instant::now();
    let result = usage(path, cancel, |usage| {
        if last.elapsed() < Duration::from_millis(100) {
            return true;
        }
        last = Instant::now();
        post(Reply::Usage(id, Measuring::Progress(*usage)))
    });
    let measuring = match result {
        Ok(Some(usage)) => Measuring::Done(usage),
        Ok(None) => return,
        Err(e) => Measuring::Failed(e),
    };
    post(Reply::Usage(id, measuring));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_reads_respect_cloud_flags_on_either_side_of_a_link() {
        use windows::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            FILE_ATTRIBUTE_REPARSE_POINT,
        };
        let link = FILE_ATTRIBUTE_REPARSE_POINT.0;
        assert!(content_is_remote(link, FILE_ATTRIBUTE_OFFLINE.0));
        assert!(content_is_remote(
            link | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0,
            0
        ));
        assert!(!content_is_remote(link, 0));
    }

    #[test]
    fn props_workers_keep_busy_slots_and_start_only_the_latest_pending_job() {
        let mut workers = PropsWorkers::default();
        let (release_first, first) = std::sync::mpsc::channel::<()>();
        let (_release_second, second) = std::sync::mpsc::channel::<()>();
        workers.submit(move || {
            let _ = first.recv();
        });
        workers.submit(move || {
            let _ = second.recv();
        });

        let (started, jobs) = std::sync::mpsc::channel();
        for id in 1..=3 {
            let started = started.clone();
            workers.submit(move || started.send(id).unwrap());
        }
        assert_eq!(workers.running.len(), MAX_PROPS_WORKERS);
        assert!(workers.pending.is_some());
        assert!(jobs.try_recv().is_err());

        release_first.send(()).unwrap();
        workers.running.remove(0).join().unwrap();
        workers.start_waiting();
        assert_eq!(jobs.recv_timeout(Duration::from_secs(5)).unwrap(), 3);
        assert!(jobs.try_recv().is_err());
        workers.running.pop().unwrap().join().unwrap();

        let (release_third, third) = std::sync::mpsc::channel::<()>();
        workers.submit(move || {
            let _ = third.recv();
        });
        workers.submit(move || started.send(4).unwrap());
        assert!(workers.pending.is_some());
        workers.discard_pending();
        release_third.send(()).unwrap();
        workers.running.pop().unwrap().join().unwrap();
        workers.start_waiting();
        assert!(workers.pending.is_none());
        assert!(jobs.try_recv().is_err());
    }
    #[test]
    fn file_version() {
        let notepad =
            PathBuf::from(std::env::var("SystemRoot").unwrap()).join(r"System32\notepad.exe");
        let found = read(&notepad).unwrap().version.unwrap();
        assert_eq!(
            found
                .split('.')
                .filter(|n| n.parse::<u16>().is_ok())
                .count(),
            4,
            "{found}"
        );
        let text = std::env::temp_dir().join(format!("enyfile-version-{}.txt", std::process::id()));
        std::fs::write(&text, "no version here").unwrap();
        assert_eq!(read(&text).unwrap().version, None);
        let _ = std::fs::remove_file(&text);
    }
    #[test]
    fn zone_identifier() {
        let text = b"[ZoneTransfer]\r\nZoneId=3\r\nReferrerUrl=https://example.com/download\r\nHostUrl=https://example.com/files/sample.zip\r\n";
        assert_eq!(
            parse_zone(text),
            Zone {
                id: Some(3),
                host: Some("https://example.com/files/sample.zip".into()),
                referrer: Some("https://example.com/download".into())
            }
        );
        // UTF-16 with a BOM, keys in any case, other sections ignored.
        let wide: Vec<u8> = "\u{FEFF}[Other]\nHostUrl=x\n[zonetransfer]\nzoneid=4\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(
            parse_zone(&wide),
            Zone {
                id: Some(4),
                host: None,
                referrer: None
            }
        );
        assert_eq!(parse_zone(b"garbage\0\xff"), Zone::default());
    }
    #[test]
    fn sha_cache_validates_files_and_bypasses_hits_on_request() {
        let dir = std::env::temp_dir().join(format!("enyfile-sha-cache-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("file.txt");
        let moved = dir.join("moved.txt");
        let cache = Mutex::new(ShaCache::default());
        let stop = AtomicBool::new(false);
        std::fs::write(&path, b"initial").unwrap();
        let calculate = |force| cached_sha256(&cache, &path, force, &stop, |_| true);
        let (initial, cached) = calculate(false).unwrap().unwrap();
        assert!(!cached);
        assert_eq!(
            cached_sha256(&cache, &path, false, &stop, |_| panic!(
                "cache hit read data"
            ))
            .unwrap(),
            Some((initial.clone(), true))
        );
        assert_eq!(calculate(true).unwrap(), Some((initial.clone(), false)));
        std::fs::write(&path, b"modified content").unwrap();
        assert_ne!(calculate(false).unwrap().unwrap().0, initial);
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::rename(&path, &moved).unwrap();
        assert!(calculate(false).is_err());
        std::fs::write(&path, b"modified content").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!(!calculate(false).unwrap().unwrap().1);
        let count = cache.lock().unwrap().0[0].request;
        assert!(
            cached_sha256(&cache, &path, true, &stop, |_| false)
                .unwrap()
                .is_none()
        );
        assert!(
            cached_sha256(&cache, &path, true, &stop, |_| {
                std::fs::write(&path, b"changed during hash").unwrap();
                true
            })
            .is_err()
        );
        assert_eq!(cache.lock().unwrap().0[0].request, count);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(moved).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn sha_cache_evicts_the_lru_and_preserves_newer_results() {
        let stamp = ShaStamp::at_path(&std::env::current_exe().unwrap()).unwrap();
        let mut cache = ShaCache::default();
        let entry = |number: u32, request| ShaEntry {
            path: number.to_string().into(),
            stamp: stamp.clone(),
            request,
            hex: request.to_string(),
        };
        for number in 0..100 {
            cache.insert(entry(number, 2));
        }
        let first = Path::new("0");
        assert_eq!(cache.get(first, &stamp).as_deref(), Some("2"));
        cache.insert(entry(100, 3));
        cache.insert(entry(0, 1));
        assert_eq!(cache.0.len(), 100);
        assert!(cache.get(Path::new("1"), &stamp).is_none());
        assert_eq!(cache.get(first, &stamp).as_deref(), Some("2"));
    }

    #[test]
    fn sha256_streams_and_cancel() {
        let dir = std::env::temp_dir().join(format!("enyfile-props-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("abc.txt");
        std::fs::write(&file, "abc").unwrap();
        let never = AtomicBool::new(false);
        assert_eq!(
            sha256(&file, &never, |_| true).unwrap().as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        let empty = dir.join("empty");
        std::fs::write(&empty, "").unwrap();
        assert_eq!(
            sha256(&empty, &never, |_| true).unwrap().as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(
            sha256(&dir.join("missing"), &AtomicBool::new(true), |_| true).unwrap(),
            None
        );
        assert_eq!(sha256(&file, &never, |_| false).unwrap(), None);
        // A downloaded file: the browser's stream shows up in the streams and as the zone.
        let mut stream = file.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let zone = "[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=https://example.com/a.zip\r\n";
        std::fs::write(PathBuf::from(stream), zone).unwrap();
        let info = read(&file).unwrap();
        assert_eq!(info.size, 3);
        assert_eq!(
            info.streams,
            vec![("Zone.Identifier".to_string(), zone.len() as u64)]
        );
        assert_eq!(
            info.zone.unwrap().host.as_deref(),
            Some("https://example.com/a.zip")
        );
        assert!(read(&dir).unwrap().streams.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn usage_checks_progress_and_cancellation_at_a_failed_metadata_boundary() {
        use std::cell::Cell;
        let dir = std::env::temp_dir().join(format!("enyfile-usage-errors-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..513 {
            std::fs::write(dir.join(i.to_string()), b"x").unwrap();
        }
        let count = Cell::new(0);
        let cancel = AtomicBool::new(false);
        let mut checkpoints = Vec::new();
        let total = usage_with_metadata(
            &dir,
            &cancel,
            |total| {
                checkpoints.push(count.get());
                assert_eq!(
                    (count.get(), total.files, total.size, total.unreadable),
                    if count.get() == 512 {
                        (512, 511, 511, 0)
                    } else {
                        (513, 512, 512, 1)
                    }
                );
                true
            },
            |entry| {
                count.set(count.get() + 1);
                if count.get() == 512 {
                    Err(std::io::ErrorKind::PermissionDenied.into())
                } else {
                    entry.metadata()
                }
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(checkpoints, [512, 513]);
        assert_eq!(total.unreadable, 1);

        for stop_after in [1, 512] {
            count.set(0);
            cancel.store(false, Ordering::Relaxed);
            let result = usage_with_metadata(
                &dir,
                &cancel,
                |_| panic!("cancellation should precede progress"),
                |_| {
                    count.set(count.get() + 1);
                    if count.get() == stop_after {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    Err(std::io::ErrorKind::PermissionDenied.into())
                },
            )
            .unwrap();
            assert_eq!(result, None);
            assert_eq!(count.get(), stop_after);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn folder_usage_skips_links() {
        let dir = std::env::temp_dir().join(format!("enyfile-usage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(r"a\b")).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        std::fs::write(dir.join("one.txt"), "12345").unwrap();
        std::fs::write(dir.join(r"a\b\two.bin"), vec![7u8; 100_000]).unwrap();
        // A junction back to the top folder: entering it would loop.
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(dir.join(r"a\loop"))
            .arg(&dir)
            .output()
            .unwrap();
        assert!(made.status.success());
        let never = AtomicBool::new(false);
        let found = usage(&dir, &never, |_| true).unwrap().unwrap();
        assert_eq!(
            (
                found.size,
                found.files,
                found.folders,
                found.links,
                found.unreadable
            ),
            (100_005, 2, 3, 1, 0)
        );
        assert_eq!(usage(&dir, &AtomicBool::new(true), |_| true).unwrap(), None);
        assert_eq!(usage(&dir, &never, |_| false).unwrap(), None);
        assert!(usage(&dir.join("missing"), &never, |_| true).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn formatting() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(26004123), "26,004,123");
        assert_eq!(attribute_names(0x21), "読み取り専用、アーカイブ");
        assert_eq!(attribute_names(0), "なし");
        assert_eq!(text("a\u{202E}b"), "a[RLO]b");
        assert_eq!(text(&"x".repeat(700)).chars().count(), 601);
    }
}
