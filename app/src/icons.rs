//! File icons as Windows shows them (usually the associated application's icon).
//! Pixels are produced on worker threads and shared by key; the UI thread turns each key
//! into a Slint image once.
use slint::{Rgba8Pixel, SharedPixelBuffer};
use std::{
    collections::{HashMap, VecDeque},
    io::Read,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use windows::{
    Win32::{
        Graphics::Gdi::*,
        Storage::FileSystem::*,
        System::Com::*,
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::{Interface, PCWSTR},
};

pub type Pixels = SharedPixelBuffer<Rgba8Pixel>;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    Shared(Arc<str>),
    Path {
        path: Arc<PathBuf>,
        version: Option<(SystemTime, u64)>,
    },
}

impl Key {
    pub fn is_path(&self) -> bool {
        matches!(self, Self::Path { .. })
    }
}

/// Icon pixels by key, with the failed lookups so far and when the last one was made.
/// A lookup can fail while the Shell is busy; a cached failure would leave a generic icon
/// for good, so failures are retried, spaced out so that one folder full of the same kind
/// (hundreds of .mp4) does not use up every attempt at once.
type Lookup = (Option<Pixels>, u8, Instant);
// At most 16 MiB of 32 × 32 RGBA pixels, plus keys and cache bookkeeping.
const FILE_LIMIT: usize = 4096;
#[derive(Default)]
struct Cache {
    generic: HashMap<Key, Lookup>,
    files: HashMap<Key, Lookup>,
    oldest: VecDeque<Key>,
}
impl Cache {
    fn get(&self, key: &Key) -> Option<&Lookup> {
        if key.is_path() {
            self.files.get(key)
        } else {
            self.generic.get(key)
        }
    }
    fn record(&mut self, key: &Key, pixels: Option<Pixels>) {
        let failures = if pixels.is_some() {
            0
        } else {
            self.get(key).map_or(1, |(_, f, _)| f.saturating_add(1))
        };
        let lookup = (pixels, failures, Instant::now());
        if key.is_path() {
            if !self.files.contains_key(key) {
                if self.files.len() == FILE_LIMIT {
                    self.files.remove(&self.oldest.pop_front().unwrap());
                }
                self.oldest.push_back(key.clone());
            }
            self.files.insert(key.clone(), lookup);
        } else {
            self.generic.insert(key.clone(), lookup);
        }
    }
}
fn store() -> &'static Mutex<Cache> {
    static STORE: OnceLock<Mutex<Cache>> = OnceLock::new();
    STORE.get_or_init(Default::default)
}
const ATTEMPTS: u8 = 8;
pub const RETRY: Duration = Duration::from_millis(700);
pub fn get(key: &Key) -> Option<Pixels> {
    store()
        .lock()
        .unwrap()
        .get(key)
        .and_then(|(pixels, _, _)| pixels.clone())
}
/// True when the worker can try this key now.
pub fn needs_lookup(key: &Key) -> bool {
    !store()
        .lock()
        .unwrap()
        .get(key)
        .is_some_and(|(pixels, failures, last)| {
            pixels.is_some() || *failures >= ATTEMPTS || last.elapsed() < RETRY
        })
}
fn record(key: &Key, pixels: Option<Pixels>) {
    store().lock().unwrap().record(key, pixels);
}

/// Files whose icon is stored in the file itself: these need a per-file lookup.
pub fn per_file(ext: &str) -> bool {
    matches!(
        ext.to_lowercase().as_str(),
        "exe" | "lnk" | "ico" | "url" | "cur" | "ani" | "scr"
    )
}
/// Icon shared by every item of a kind: one per extension, one for folders.
pub fn type_key(ext: &str, directory: bool) -> Key {
    Key::Shared(if directory {
        "<folder>".into()
    } else {
        format!(".{}", ext.to_lowercase()).into()
    })
}
/// Looks up and caches the type icon (by extension only, no disk access). Worker threads only.
pub fn ensure_type(key: &Key, directory: bool) {
    let Key::Shared(name) = key else {
        return;
    };
    if !needs_lookup(key) {
        return;
    }
    let probe = if directory {
        "folder".to_string()
    } else {
        format!("x{name}")
    };
    let attributes = if directory {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    record(key, shell_icon(&probe, attributes, SHGFI_USEFILEATTRIBUTES));
}
pub fn ensure_entry(key: &Key) -> bool {
    let Key::Path { path, .. } = key else {
        return false;
    };
    ensure_path(key, &crate::shell::shell_path(path))
}

/// Looks up and caches the icon of one file or drive (reads the file). Worker threads only.
pub fn ensure_path(key: &Key, path: &Path) -> bool {
    if !needs_lookup(key) {
        return get(key).is_some();
    }
    let pixels = if stays_local(path) {
        shell_icon(
            &path.to_string_lossy(),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            SHGFI_FLAGS(0),
        )
    } else {
        let ext = path.extension().unwrap_or_default().to_string_lossy();
        shell_icon(
            &format!("x.{ext}"),
            FILE_ATTRIBUTE_NORMAL,
            SHGFI_USEFILEATTRIBUTES,
        )
    };
    let loaded = pixels.is_some();
    record(key, pixels);
    loaded
}

/// A shortcut's icon comes from the place it names (icon file or target). Only local places
/// are followed: a remote one would make the Shell connect to a server (with the user's
/// credentials) just because a folder or search result was listed, or stall this worker until
/// a share times out. Anything unclear gets the generic icon of its kind.
fn stays_local(path: &Path) -> bool {
    let ext = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    let named = match ext.as_str() {
        "lnk" => link_places(path).filter(|places| !places.is_empty()),
        "url" => read_url_places(path),
        _ => return true,
    };
    named.is_some_and(|places| places.iter().all(|p| local(p)))
}

// Internet shortcuts contain a URL and a few settings. Allow room for both
// encodings and read one extra byte to detect an incomplete read at the limit.
const URL_BYTES: usize = 64 * 1024;
fn read_url_places(path: &Path) -> Option<Vec<String>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(URL_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= URL_BYTES).then(|| url_places(&bytes))
}
/// The shortcut's icon file and target, as stored (not resolved: resolving searches).
fn link_places(path: &Path) -> Option<Vec<String>> {
    // SAFETY: The worker owns an STA, the paths are NUL-terminated, and link outputs use writable slices.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        link.cast::<IPersistFile>()
            .ok()?
            .Load(PCWSTR(wide.as_ptr()), STGM_READ)
            .ok()?;
        let text = |buffer: &[u16]| {
            String::from_utf16_lossy(&buffer[..buffer.iter().position(|&c| c == 0).unwrap_or(0)])
        };
        let mut icon = [0u16; 1024];
        let mut index = 0;
        link.GetIconLocation(&mut icon, &mut index).ok()?;
        let mut target = [0u16; 1024];
        link.GetPath(&mut target, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .ok()?;
        Some(
            [text(&icon), text(&target)]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect(),
        )
    }
}
/// An Internet shortcut's icon file and, for a file: URL, its target.
fn url_places(bytes: &[u8]) -> Vec<String> {
    let text = match bytes {
        [0xFF, 0xFE, rest @ ..] => String::from_utf16_lossy(
            &rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect::<Vec<_>>(),
        ),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    };
    let mut places = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.trim().split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if key == "iconfile" && !value.trim().is_empty() {
            places.push(value.trim().to_string());
        } else if key == "url"
            && value
                .trim()
                .get(..5)
                .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
        {
            // file:///C:/x is local; file://server/share and file:////server are not.
            let rest = value.trim()[5..].trim_start_matches('/');
            let slashes = value.trim()[5..].len() - rest.len();
            places.push(if slashes == 3 {
                rest.replace('/', "\\")
            } else {
                format!(r"\\{rest}")
            });
        }
    }
    places
}
/// On a local drive (or relative to the shortcut, which is being listed anyway).
fn local(place: &str) -> bool {
    let place = expand(place);
    let place = place.strip_prefix(r"\\?\").unwrap_or(&place);
    if place.starts_with(r"\\")
        || place.starts_with("//")
        || place
            .get(..4)
            .is_some_and(|s| s.eq_ignore_ascii_case(r"UNC\"))
    {
        return false;
    }
    let bytes = place.as_bytes();
    if bytes.len() < 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return !place.contains('%');
    }
    let root: Vec<u16> = format!("{}:\\", bytes[0] as char)
        .encode_utf16()
        .chain(Some(0))
        .collect();
    // DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_CDROM, DRIVE_RAMDISK (not DRIVE_REMOTE).
    matches!(
        // SAFETY: root is a locally owned NUL-terminated string live through the call.
        unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) },
        2 | 3 | 5 | 6
    )
}
/// `%NAME%` as Windows expands it in icon locations; unknown names stay as they are.
fn expand(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        let Some(len) = rest[start + 1..].find('%') else {
            break;
        };
        let name = &rest[start + 1..start + 1 + len];
        out.push_str(&rest[..start]);
        match std::env::var(name) {
            Ok(value) if !name.is_empty() => out.push_str(&value),
            _ => out.push_str(&rest[start..start + len + 2]),
        }
        rest = &rest[start + len + 2..];
    }
    out + rest
}

fn shell_icon(
    path: &str,
    attributes: FILE_FLAGS_AND_ATTRIBUTES,
    extra: SHGFI_FLAGS,
) -> Option<Pixels> {
    let wide: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain(Some(0))
        .collect();
    let mut info = SHFILEINFOW::default();
    // Until the process's system image list exists, lookups made at the same time from
    // several threads (panes listing at startup) succeed without an icon: one at a time
    // until the first icon comes, then in parallel.
    static READY: AtomicBool = AtomicBool::new(false);
    static FIRST: Mutex<()> = Mutex::new(());
    let _first =
        (!READY.load(Ordering::Acquire)).then(|| FIRST.lock().unwrap_or_else(|e| e.into_inner()));
    // Large icons (32 px, more with a larger Shell icon size), cut to 32 px, shown at 16
    // logical px: sharp at 100-200 % scaling.
    // SAFETY: The path buffer is terminated and info has the exact ABI size supplied.
    let ok = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attributes,
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON | extra,
        )
    };
    if !info.hIcon.is_invalid() {
        READY.store(true, Ordering::Release);
    }
    drop(_first);
    if ok == 0 || info.hIcon.is_invalid() {
        return None;
    }
    let pixels = icon_pixels(info.hIcon);
    // SAFETY: SHGFI_ICON transferred this icon handle to us and pixel extraction has finished.
    unsafe {
        let _ = DestroyIcon(info.hIcon);
    }
    pixels.map(|p| shrink(p, SIZE))
}

/// Icon pixels are kept at this size at most.
const SIZE: u32 = 32;
/// Area-averaged downscale to `to` px. The renderer's bilinear filter reads only 2x2 source
/// pixels, so drawing a 48 px icon at 16 px skips pixels and breaks thin lines into jaggies.
fn shrink(pixels: Pixels, to: u32) -> Pixels {
    let (w, h) = (pixels.width(), pixels.height());
    if w <= to && h <= to {
        return pixels;
    }
    let (tw, th) = ((w * to / w.max(h)).max(1), (h * to / w.max(h)).max(1));
    // Premultiplied, so transparent pixels do not darken the edges.
    let src: Vec<[f32; 4]> = pixels
        .as_slice()
        .iter()
        .map(|p| {
            let a = p.a as f32 / 255.0;
            [p.r as f32 * a, p.g as f32 * a, p.b as f32 * a, p.a as f32]
        })
        .collect();
    // Each output pixel covers `scale` source pixels per axis, partly at the ends.
    let weights = |from: u32, into: u32| -> Vec<Vec<(usize, f32)>> {
        let scale = from as f32 / into as f32;
        (0..into)
            .map(|d| {
                let (start, end) = (d as f32 * scale, (d + 1) as f32 * scale);
                (start.floor() as u32..(end.ceil() as u32).min(from))
                    .map(|s| {
                        (
                            s as usize,
                            ((s + 1) as f32).min(end) - (s as f32).max(start),
                        )
                    })
                    .filter(|&(_, cover)| cover > 0.0)
                    .map(|(s, cover)| (s, cover / scale))
                    .collect()
            })
            .collect()
    };
    let (across, down) = (weights(w, tw), weights(h, th));
    let mut out = Vec::with_capacity((tw * th * 4) as usize);
    for rows in &down {
        for cols in &across {
            let mut sum = [0f32; 4];
            for &(y, wy) in rows {
                for &(x, wx) in cols {
                    let p = src[y * w as usize + x];
                    for c in 0..4 {
                        sum[c] += p[c] * wx * wy;
                    }
                }
            }
            let a = sum[3];
            let color = |v: f32| {
                if a > 0.0 {
                    (v * 255.0 / a).round().clamp(0.0, 255.0) as u8
                } else {
                    0
                }
            };
            out.extend([
                color(sum[0]),
                color(sum[1]),
                color(sum[2]),
                a.round().clamp(0.0, 255.0) as u8,
            ]);
        }
    }
    SharedPixelBuffer::clone_from_slice(&out, tw, th)
}

/// HICON -> RGBA. Uses the alpha channel when present, otherwise the AND mask.
fn icon_pixels(icon: HICON) -> Option<Pixels> {
    // SAFETY: the caller keeps icon alive. GetIconInfo creates owned bitmap copies;
    // both are deleted even if read fails. Dimensions are bounded before allocation,
    // and a 32-bit top-down DIB needs exactly w*h*4 writable bytes for GetDIBits.
    unsafe {
        let mut info = ICONINFO::default();
        GetIconInfo(icon, &mut info).ok()?;
        let read = |bitmap: HBITMAP| -> Option<(u32, u32, Vec<u8>)> {
            if bitmap.is_invalid() {
                return None;
            }
            let mut bm = BITMAP::default();
            if GetObjectW(
                HGDIOBJ(bitmap.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut _ as *mut _),
            ) == 0
            {
                return None;
            }
            // Icons are at most 256 px (a monochrome mask is twice as tall); anything else is
            // refused, which also keeps w * h * 4 far from overflowing.
            let size = 1..=1024;
            if !size.contains(&bm.bmWidth) || !size.contains(&bm.bmHeight.saturating_abs()) {
                return None;
            }
            let (w, h) = (bm.bmWidth as u32, bm.bmHeight.unsigned_abs());
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w as i32;
            bmi.bmiHeader.biHeight = -(h as i32); // top-down
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB.0;
            let mut buffer = vec![0u8; (w * h * 4) as usize];
            let dc = CreateCompatibleDC(None);
            let lines = GetDIBits(
                dc,
                bitmap,
                0,
                h,
                Some(buffer.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            let _ = DeleteDC(dc);
            (lines != 0).then_some((w, h, buffer))
        };
        let color = read(info.hbmColor);
        let mask = read(info.hbmMask);
        let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
        let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
        let (w, h, mut bgra) = color?;
        let has_alpha = bgra.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
        for (i, p) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p.swap(0, 2); // BGRA -> RGBA
            if !has_alpha {
                // Old-style icon: a white AND-mask pixel means transparent.
                let transparent = mask
                    .as_ref()
                    .is_some_and(|(_, _, m)| m.get(i * 4).is_some_and(|&v| v != 0));
                p[3] = if transparent { 0 } else { 255 };
            }
        }
        Some(SharedPixelBuffer::clone_from_slice(&bgra, w, h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn file_cache_evicts_old_versions_and_preserves_displayed_pixels() {
        let mut cache = Cache::default();
        let generic = type_key("ico", false);
        let drive = Key::Shared("<drive C>".into());
        let path_key = |path: &str, version| Key::Path {
            path: Arc::new(PathBuf::from(path)),
            version,
        };
        let old = path_key("example.ico", Some((SystemTime::UNIX_EPOCH, 1)));
        let new = path_key("example.ico", Some((SystemTime::UNIX_EPOCH, 2)));
        let junction = path_key("GodMode.{ED7BA470-8E54-465E-825C-99712043E01C}", None);
        let pixel = || Pixels::new(SIZE, SIZE);
        cache.record(&generic, Some(pixel()));
        cache.record(&drive, Some(pixel()));
        cache.record(&old, Some(pixel()));
        let displayed = slint::Image::from_rgba8(cache.get(&old).unwrap().0.clone().unwrap());
        cache.record(&old, Some(pixel()));
        cache.record(&junction, Some(pixel()));
        for index in 2..FILE_LIMIT {
            cache.record(&path_key(&format!("file{index}.ico"), None), None);
        }

        cache.record(&new, Some(pixel()));

        assert_eq!(cache.files.len(), FILE_LIMIT);
        assert_eq!(cache.oldest.len(), FILE_LIMIT);
        assert!(cache.get(&old).is_none());
        assert!(cache.get(&new).unwrap().0.is_some());
        assert!(cache.get(&generic).unwrap().0.is_some());
        assert_eq!(displayed.to_rgba8().unwrap().width(), SIZE);

        cache.record(&old, Some(pixel()));
        assert!(cache.get(&old).unwrap().0.is_some());
        assert!(cache.get(&junction).is_none());
        assert!(cache.get(&drive).unwrap().0.is_some());
    }

    #[test]
    fn saved_shortcut_icon_is_reloaded() {
        let _com = crate::shell::Apartment::new().unwrap();
        let dir = std::env::temp_dir().join(format!("enyfile-icon-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shortcut = dir.join("program.lnk");
        let system = Path::new(&std::env::var("SystemRoot").unwrap()).join("system32");
        let wide =
            |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain(Some(0)).collect() };
        let file = wide(&shortcut);
        let target = wide(&system.join("notepad.exe"));
        let source = wide(&system.join("shell32.dll"));
        // SAFETY: The test STA owns the ShellLink and all path buffers are terminated through their calls.
        let save = |index| unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            link.SetPath(PCWSTR(target.as_ptr())).unwrap();
            link.SetIconLocation(PCWSTR(source.as_ptr()), index)
                .unwrap();
            link.cast::<IPersistFile>()
                .unwrap()
                .Save(PCWSTR(file.as_ptr()), true)
                .unwrap();
        };
        let load = || {
            let (_, rows, _) = crate::listing::read(&dir, false, || {}).unwrap();
            let key = rows
                .into_iter()
                .find(|row| row.name == "program.lnk")
                .unwrap()
                .icon;
            ensure_path(&key, &shortcut);
            let pixels = get(&key).unwrap();
            (key, pixels)
        };
        save(0);
        let (before_key, before) = load();
        save(1);
        let (after_key, after) = load();
        std::fs::remove_file(&shortcut).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        assert_ne!(before_key, after_key);
        assert_ne!(before.as_bytes(), after.as_bytes());
    }

    #[test]
    fn file_icons_release_source_files() {
        let _com = crate::shell::Apartment::new().unwrap();
        let dir = std::env::temp_dir().join(format!("enyfile-icon-release-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = Path::new(&std::env::var("SystemRoot").unwrap()).join("system32/notepad.exe");
        let path = dir.join("program.exe");
        std::fs::copy(source, &path).unwrap();
        let key = Key::Path {
            path: Arc::new(path.clone()),
            version: None,
        };
        ensure_path(&key, &path);
        assert!(get(&key).is_some());
        let shortcut = dir.join("program.lnk");
        // SAFETY: The test STA owns the ShellLink and the path buffers are live and terminated.
        unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            let target: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            link.SetPath(PCWSTR(target.as_ptr())).unwrap();
            let file: Vec<u16> = shortcut.as_os_str().encode_wide().chain(Some(0)).collect();
            link.cast::<IPersistFile>()
                .unwrap()
                .Save(PCWSTR(file.as_ptr()), true)
                .unwrap();
        }
        let key = Key::Path {
            path: Arc::new(shortcut.clone()),
            version: None,
        };
        ensure_path(&key, &shortcut);
        assert!(get(&key).is_some());
        std::fs::remove_file(&shortcut).expect("icon lookup must not keep the shortcut locked");
        std::fs::remove_file(&path).expect("icon lookup must not keep the executable locked");
        std::fs::remove_dir(&dir).unwrap();
    }
    #[test]
    fn local_places() {
        let windows = std::env::var("SystemRoot").unwrap();
        for (place, ok) in [
            (r"\\server\share\icon.ico", false),
            (r"\\?\UNC\server\share\x.exe", false),
            ("//server/share/x.exe", false),
            (r"%SystemRoot%\system32\shell32.dll", true),
            (r"%NO_SUCH_VARIABLE_ENYFILE%\x.ico", false),
            (&format!(r"{windows}\notepad.exe"), true),
            (&format!(r"\\?\{windows}\notepad.exe"), true),
            ("icon.ico", true),
            // Byte 4 falls inside a character: must not be sliced there.
            ("あいう.ico", true),
            (r"\\?\あいう.ico", true),
        ] {
            assert_eq!(local(place), ok, "{place}");
        }
        assert_eq!(expand("%SystemRoot%-%%-%x"), format!("{windows}-%%-%x"));
    }
    /// Audit #9: the size check still lets real icons through.
    #[test]
    fn type_icons_still_load() {
        let _com = crate::shell::Apartment::new().unwrap();
        for (probe, attributes) in [
            ("x.txt", FILE_ATTRIBUTE_NORMAL),
            ("folder", FILE_ATTRIBUTE_DIRECTORY),
        ] {
            let pixels = shell_icon(probe, attributes, SHGFI_USEFILEATTRIBUTES).unwrap();
            assert!(
                (16..=256).contains(&pixels.width()) && pixels.width() == pixels.height(),
                "{probe}"
            );
        }
    }
    /// A shell junction (GodMode.{CLSID}) shows its virtual folder's icon, not the folder's.
    #[test]
    fn junction_has_its_own_icon() {
        let _com = crate::shell::Apartment::new().unwrap();
        let dir = std::env::temp_dir()
            .join(format!("enyfile-junction-{}", std::process::id()))
            .join("GodMode.{ED7BA470-8E54-465E-825C-99712043E01C}");
        std::fs::create_dir_all(&dir).unwrap();
        let (_, rows, _) = crate::listing::read(dir.parent().unwrap(), false, || {}).unwrap();
        let key = &rows[0].icon;
        assert!(key.is_path());
        assert!(ensure_entry(key));
        let junction = get(key).unwrap();
        let folder =
            shell_icon("folder", FILE_ATTRIBUTE_DIRECTORY, SHGFI_USEFILEATTRIBUTES).unwrap();
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
        assert_ne!(junction.as_bytes(), folder.as_bytes());
    }
    #[test]
    fn large_icons_are_area_averaged() {
        let px = |r: u8, a: u8| [r, 0, 0, a];
        let buffer = |pixels: &[[u8; 4]], w, h| {
            SharedPixelBuffer::clone_from_slice(pixels.as_flattened(), w, h)
        };
        // One-pixel stripes of white and black: every output pixel is their mix, none skipped.
        let stripes: Vec<_> = (0..48 * 48)
            .map(|i| if i % 2 == 0 { px(255, 255) } else { px(0, 255) })
            .collect();
        let out = shrink(buffer(&stripes, 48, 48), 32);
        assert_eq!((out.width(), out.height()), (32, 32));
        // Each output pixel covers 1.5 stripes: 1/3 or 2/3 white.
        assert!(
            out.as_slice()
                .iter()
                .all(|p| [85, 170].contains(&p.r) && p.a == 255)
        );
        // A transparent neighbor makes the edge fainter, not darker.
        let edge: Vec<_> = (0..64 * 64)
            .map(|i| if i % 2 == 0 { px(255, 255) } else { px(0, 0) })
            .collect();
        let out = shrink(buffer(&edge, 64, 64), 32);
        assert!(out.as_slice().iter().all(|p| p.r == 255 && p.a == 128));
        let small = buffer(&stripes[..16 * 16], 16, 16);
        assert_eq!(shrink(small, 32).width(), 16);
    }
    #[test]
    fn url_shortcut_places() {
        let url = b"[InternetShortcut]\r\nURL=https://example.com/\r\nIconIndex=0\r\nIconFile=\\\\server\\share\\i.ico\r\n";
        assert_eq!(url_places(url), [r"\\server\share\i.ico"]);
        assert_eq!(
            url_places(b"[InternetShortcut]\nURL=file:///C:/Users/x.txt\n"),
            [r"C:\Users\x.txt"]
        );
        assert_eq!(
            url_places(b"[InternetShortcut]\nURL=file://server/share/x\n"),
            [r"\\server/share/x"]
        );
        assert!(url_places(b"[InternetShortcut]\nURL=https://example.com/\n").is_empty());
    }
    /// Audit #7: listing a shortcut to a share must not make the Shell connect to it.
    #[test]
    fn shortcuts_to_shares_get_the_generic_icon() {
        let _com = crate::shell::Apartment::new().unwrap();
        let dir = std::env::temp_dir().join(format!("enyfile-icons-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let windows = std::env::var("SystemRoot").unwrap();
        let shortcut = |name: &str, target: &str, icon: &str| {
            let path = dir.join(name);
            // SAFETY: The test STA owns the ShellLink and the path buffers are live and terminated.
            unsafe {
                let link: IShellLinkW =
                    CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
                let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
                let target = wide(target);
                link.SetPath(PCWSTR(target.as_ptr())).unwrap();
                if !icon.is_empty() {
                    let icon = wide(icon);
                    link.SetIconLocation(PCWSTR(icon.as_ptr()), 0).unwrap();
                }
                let file = path
                    .as_os_str()
                    .encode_wide()
                    .chain(Some(0))
                    .collect::<Vec<u16>>();
                link.cast::<IPersistFile>()
                    .unwrap()
                    .Save(PCWSTR(file.as_ptr()), true)
                    .unwrap();
            }
            path
        };
        let notepad = format!(r"{windows}\notepad.exe");
        assert!(stays_local(&shortcut("local.lnk", &notepad, "")));
        assert!(!stays_local(&shortcut(
            "share.lnk",
            r"\\server\share\x.exe",
            ""
        )));
        assert!(!stays_local(&shortcut(
            "icon.lnk",
            &notepad,
            r"\\server\share\i.ico"
        )));
        std::fs::write(dir.join("share.url"), "[InternetShortcut]\r\nURL=https://example.com/\r\nIconFile=\\\\server\\share\\i.ico\r\n").unwrap();
        assert!(!stays_local(&dir.join("share.url")));
        std::fs::write(
            dir.join("web.url"),
            "[InternetShortcut]\r\nURL=https://example.com/\r\n",
        )
        .unwrap();
        assert!(stays_local(&dir.join("web.url")));
        let utf16 = |text: &str| {
            std::iter::once(0xfeff)
                .chain(text.encode_utf16())
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>()
        };
        let encoded = dir.join("utf16.url");
        std::fs::write(
            &encoded,
            utf16("[InternetShortcut]\r\nURL=https://example.com/\r\n"),
        )
        .unwrap();
        assert!(stays_local(&encoded));
        std::fs::write(
            &encoded,
            utf16("[InternetShortcut]\r\nURL=file://server/share/file\r\n"),
        )
        .unwrap();
        assert!(!stays_local(&encoded));

        let bounded = dir.join("bounded.url");
        let mut bytes = b"[InternetShortcut]\r\nURL=https://example.com/\r\n".to_vec();
        bytes.resize(URL_BYTES, b' ');
        std::fs::write(&bounded, &bytes).unwrap();
        assert!(stays_local(&bounded));
        bytes.push(b' ');
        std::fs::write(&bounded, bytes).unwrap();
        assert!(!stays_local(&bounded));
        assert!(stays_local(&dir.join("other.exe")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
