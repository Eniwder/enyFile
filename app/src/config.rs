//! User settings in a JSON file. Unknown keys are kept when saving, so the file can grow
//! (themes, transparency, ...) without losing anything.
//!
//! ```json
//! {
//!   "places": { "desktop": "D:\\Desk", "pictures": "...", "videos": "...", "music": "..." },
//!   "bookmarks": [ { "name": "Work", "path": "D:\\Work" } ],
//!   "agent": { "cli": "codex", "path": "", "access": "folder", "folders": [ "H:\\Pictures" ] }
//! }
//! ```
//! A missing place falls back to the Windows known folder (including OneDrive redirection).
use crate::{agent, theme};
use serde_json::{Value, json};
use std::{
    fs, io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS},
        Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW},
    },
    core::PCWSTR,
};

pub const PLACES: [&str; 5] = ["desktop", "documents", "pictures", "videos", "music"];
/// Optional list columns, in `Config::columns` order.
pub const COLUMNS: [&str; 5] = ["size", "date", "time", "attr", "kind"];

/// Last window placement in physical pixels: outer position, inner size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Bookmark {
    pub name: String,
    pub path: PathBuf,
}
pub struct Config {
    file: PathBuf,
    saved_settings: Value,
    /// What `load` had to do about the file, for the history line at startup.
    pub notice: Option<String>,
    /// The file could not be read: saving would replace settings that may still be there.
    blocked: bool,
    /// Places set by the user; None means the Windows known folder.
    pub places: [Option<PathBuf>; 5],
    pub bookmarks: Vec<Bookmark>,
    /// Left pane share of the width (0.15..=0.85).
    pub split: f32,
    /// Splitter positions as fractions: 3 side by side (2 boundaries), 3 stacked (2), 4 panes (x, y).
    pub split3_columns: [f32; 2],
    pub split3_rows: [f32; 2],
    pub split4: [f32; 2],
    /// Agent panel height as a share of the room under the toolbar (its splitter).
    pub agent_split: f32,
    /// Alt+Z: list hidden files too, per pane.
    pub show_hidden: [bool; 4],
    /// Panes shown: 2 (side by side), 3 (stacked) or 4 (2x2).
    pub panes: usize,
    /// 3-pane layout: three tall panes side by side instead of stacked wide ones.
    pub three_columns: bool,
    /// View > 属性の表示: the A R H S column.
    /// View > 列: size, date, time, attributes, type.
    pub columns: [bool; 5],
    /// Folders the panes open at startup; None = the sandbox (development) or Desktop / Documents.
    pub start: [Option<PathBuf>; 2],
    /// Window opacity, 0.3..=1.0.
    pub opacity: f32,
    /// Base colors in `theme::BASE` order.
    pub colors: Vec<slint::Color>,
    /// Extension rules: ("ZIP;RAR", color), first match wins.
    pub extension_colors: Vec<(String, slint::Color)>,
    pub font_family: String,
    pub font_size: f32,
    /// Recursive search enters junctions and symbolic links to folders (off: cycles and
    /// unexpectedly huge trees such as a link to a drive root are left alone). 設定 > その他.
    pub search_links: bool,
    pub duplicates_exact: bool,
    /// Allow drags between this window's panes; external drops are always enabled.
    pub pane_drag_drop: bool,
    /// Same-pane folder drops may move only; never copy in place.
    pub intra_pane_move: bool,
    pub drives_in_toolbar: bool,
    /// Shift+letter: the folder last shown on each drive ("D:"), saved on exit.
    pub drive_dirs: std::collections::BTreeMap<String, PathBuf>,
    /// Where the window was when it was last closed; None = Slint's default placement.
    pub window: Option<Placement>,
    /// Ctrl+I: false = "cli": "none", the agent turned off (e.g. where its use is not allowed).
    pub agent_enabled: bool,
    /// Ctrl+I: the agent CLI's program (None = looked for), where it may write, and the
    /// folders `Access::Extra` adds.
    pub agent_path: Option<PathBuf>,
    pub agent_access: agent::Access,
    pub agent_folders: Vec<PathBuf>,
    /// With `Access::Folder` / `Extra`: the other shown panes' folders are writable too.
    pub agent_panes: bool,
    /// The memory file's text as the user last accepted it. Kept here, where the sandboxed
    /// agent cannot write; None until the first start that knows it.
    pub agent_memory_approved: Option<String>,
}
fn default_extensions() -> Vec<(String, slint::Color)> {
    theme::EXTENSIONS
        .iter()
        .map(|(e, c)| (e.to_string(), theme::parse(c).unwrap()))
        .collect()
}

/// The Windows default for place `index` (desktop, documents, pictures, videos, music).
pub fn known_folder(index: usize) -> Option<PathBuf> {
    use windows::Win32::{System::Com::CoTaskMemFree, UI::Shell::*};
    let id = [
        FOLDERID_Desktop,
        FOLDERID_Documents,
        FOLDERID_Pictures,
        FOLDERID_Videos,
        FOLDERID_Music,
    ][index];
    // SAFETY: Success returns owned, NUL-terminated task memory, copied and freed below.
    unsafe {
        let path = SHGetKnownFolderPath(&id, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let result = path.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(path.0 as *const _));
        result
    }
}

fn hidden_flags(value: &Value) -> [bool; 4] {
    // Older files stored one flag for both panes.
    if let Some(flag) = value.as_bool() {
        return [flag; 4];
    }
    std::array::from_fn(|i| value[i].as_bool().unwrap_or(false))
}

// Keep the lock file beside the JSON: replacing the JSON must not replace the lock.
fn lock_settings(file: &Path) -> io::Result<fs::File> {
    if let Some(dir) = file.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(file.with_extension("json.lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn set_aside_broken(file: &Path, stamp: &str) -> io::Result<PathBuf> {
    let wide = |path: &Path| {
        crate::shell::verbatim(path)
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let from = wide(file);
    let base = format!("json.broken-{stamp}");
    for n in 1..=100 {
        let aside = if n == 1 {
            file.with_extension(&base)
        } else {
            file.with_extension(format!("{base}-{n}"))
        };
        let to = wide(&aside);
        // Both buffers are terminated and remain alive for the call. Flags 0 forbids replacement.
        // SAFETY: Both owned arguments are terminated UTF-16 paths live through the call.
        match unsafe {
            MoveFileExW(
                PCWSTR(from.as_ptr()),
                PCWSTR(to.as_ptr()),
                MOVE_FILE_FLAGS(0),
            )
        } {
            Ok(()) => return Ok(aside),
            Err(e)
                if [ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS]
                    .iter()
                    .any(|c| e.code() == c.to_hresult()) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "設定ファイルの退避先を確保できません",
    ))
}

fn parse_settings(bytes: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
}

fn is_bookmark(value: &Value) -> bool {
    value["name"].is_string() && value["path"].is_string()
}

fn read_bookmarks(value: Option<&Value>) -> Vec<Bookmark> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|bookmark| {
            Some(Bookmark {
                name: bookmark["name"].as_str()?.to_string(),
                path: PathBuf::from(bookmark["path"].as_str()?),
            })
        })
        .collect()
}

fn bookmark_settings(bookmarks: &[Bookmark]) -> Value {
    Value::Array(
        bookmarks
            .iter()
            .map(|b| json!({ "name": b.name, "path": b.path.to_string_lossy() }))
            .collect(),
    )
}

fn is_extension_color(rule: &Value) -> bool {
    rule["exts"].is_string() && rule["color"].as_str().and_then(theme::parse).is_some()
}

fn unreadable_items(value: &Value, valid: impl Fn(&Value) -> bool) -> impl Iterator<Item = &Value> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter(move |item| !valid(item))
}

fn merge_bookmarks(latest: &mut Value, old: &[Value], new: &[Value]) -> Result<(), String> {
    let array = latest
        .as_array_mut()
        .ok_or("ブックマーク一覧の形式が正しくありません")?;
    let valid: Vec<_> = array
        .iter()
        .filter(|b| is_bookmark(b))
        .map(|b| json!({"name": b["name"], "path": b["path"]}))
        .collect();
    if valid == old {
        // Keep custom properties of retained bookmarks and untouched malformed entries.
        let existing = std::mem::take(array);
        let mut existing: Vec<_> = existing.into_iter().map(Some).collect();
        for bookmark in new {
            let matched = existing.iter_mut().find(|entry| {
                entry.as_ref().is_some_and(|entry| {
                    entry["name"] == bookmark["name"] && entry["path"] == bookmark["path"]
                })
            });
            array.push(
                matched
                    .and_then(Option::take)
                    .unwrap_or_else(|| bookmark.clone()),
            );
        }
        array.extend(existing.into_iter().flatten().filter(|b| !is_bookmark(b)));
    } else if new.starts_with(old) {
        array.extend_from_slice(&new[old.len()..]);
    } else if valid != new {
        return Err("別のウィンドウでブックマークが編集されたため、設定を上書きしません".into());
    }
    Ok(())
}

impl Config {
    /// A missing file gives the defaults; it is created on the first save. A file that is not
    /// valid settings is set aside first (`config.json.broken-<time>`), so a save never
    /// overwrites what the user may want back; one that cannot be read at all (locked, no
    /// access) is never overwritten in this session. `notice` says what happened.
    pub fn load(file: PathBuf) -> Self {
        Self::load_with_stamp(file, || {
            jiff::ZonedDateTime::now()
                .strftime("%Y%m%d-%H%M%S")
                .to_string()
        })
    }

    fn load_with_stamp(file: PathBuf, stamp: impl FnOnce() -> String) -> Self {
        let lock = lock_settings(&file);
        let (raw, notice, blocked) = match fs::read(&file) {
            Ok(bytes) => match parse_settings(&bytes) {
                Ok(raw) if raw.is_object() => (raw, None, false),
                _ => match lock.and_then(|_lock| set_aside_broken(&file, &stamp())) {
                    Ok(aside) => (
                        json!({}),
                        Some(format!(
                            "設定ファイルが壊れていたため {} に退避し、既定の設定で起動しました",
                            aside.display()
                        )),
                        false,
                    ),
                    Err(e) => (
                        json!({}),
                        Some(format!(
                            "設定ファイルが壊れていて退避もできないため（{e}）、この起動中は設定を保存しません"
                        )),
                        true,
                    ),
                },
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (json!({}), None, false),
            Err(e) => (
                json!({}),
                Some(format!(
                    "設定ファイルを読めないため（{e}）、既定の設定で起動し、この起動中は設定を保存しません"
                )),
                true,
            ),
        };
        let mut config = Self::from_value(file, &raw);
        config.saved_settings = config.settings();
        config.notice = notice.or_else(|| {
            let malformed = [
                (
                    "ブックマーク",
                    unreadable_items(&raw["bookmarks"], is_bookmark)
                        .next()
                        .is_some(),
                ),
                (
                    "拡張子の色",
                    unreadable_items(&raw["ext_colors"], is_extension_color)
                        .next()
                        .is_some(),
                ),
                (
                    "エージェントの追加フォルダ",
                    unreadable_items(&raw["agent"]["folders"], Value::is_string)
                        .next()
                        .is_some(),
                ),
            ];
            let names: Vec<_> = malformed
                .into_iter()
                .filter_map(|(name, invalid)| invalid.then_some(name))
                .collect();
            (!names.is_empty()).then(|| {
                format!(
                    "設定ファイルに読み込めない項目があります（{}）。元の記述は保持します",
                    names.join("、")
                )
            })
        });
        config.blocked = blocked;
        config
    }
    fn from_value(file: PathBuf, raw: &Value) -> Self {
        let places = std::array::from_fn(|i| {
            raw["places"][PLACES[i]]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        });
        let split = raw["split"]
            .as_f64()
            .map_or(0.5, |v| v as f32)
            .clamp(0.15, 0.85);
        let pair = |key: &str, default: [f32; 2]| -> [f32; 2] {
            let value = |i: usize| raw[key].get(i).and_then(Value::as_f64).map(|v| v as f32);
            match (value(0), value(1)) {
                (Some(a), Some(b)) if (0.05..=0.95).contains(&a) && (0.05..=0.95).contains(&b) => {
                    [a, b]
                }
                _ => default,
            }
        };
        let thirds = pair("split3_columns", [1.0 / 3.0, 2.0 / 3.0]);
        let split3_columns = if thirds[0] < thirds[1] {
            thirds
        } else {
            [1.0 / 3.0, 2.0 / 3.0]
        };
        let thirds = pair("split3_rows", [1.0 / 3.0, 2.0 / 3.0]);
        let split3_rows = if thirds[0] < thirds[1] {
            thirds
        } else {
            [1.0 / 3.0, 2.0 / 3.0]
        };
        let split4 = pair("split4", [0.5, 0.5]);
        let agent_split = raw["agent_split"]
            .as_f64()
            .map_or(0.42, |v| v as f32)
            .clamp(0.1, 0.85);
        let show_hidden = hidden_flags(&raw["show_hidden"]);
        let panes = raw["panes"].as_u64().map_or(2, |n| n as usize).clamp(2, 4);
        // "show_attributes" is the older single switch for the attribute column.
        let attributes = raw["show_attributes"].as_bool().unwrap_or(true);
        let columns = COLUMNS.map(|key| {
            raw["columns"][key]
                .as_bool()
                .unwrap_or(if key == "attr" { attributes } else { true })
        });
        let three_columns = raw["three_columns"].as_bool().unwrap_or(false);
        let start = ["left", "right"].map(|side| {
            raw["start"][side]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
        });
        let opacity = raw["opacity"]
            .as_f64()
            .map_or(1.0, |o| o as f32)
            .clamp(0.3, 1.0);
        let bookmarks = read_bookmarks(raw.get("bookmarks"));
        let colors = theme::BASE
            .iter()
            .map(|(key, _, default)| {
                raw["colors"][*key]
                    .as_str()
                    .and_then(theme::parse)
                    .unwrap_or_else(|| theme::parse(default).unwrap())
            })
            .collect();
        let extension_colors = raw["ext_colors"]
            .as_array()
            .map(|rules| {
                rules
                    .iter()
                    .filter_map(|r| {
                        Some((
                            r["exts"].as_str()?.to_string(),
                            theme::parse(r["color"].as_str()?)?,
                        ))
                    })
                    .collect()
            })
            .unwrap_or_else(default_extensions);
        let font_family = raw["font"]["family"]
            .as_str()
            .filter(|f| !f.trim().is_empty())
            .unwrap_or(theme::DEFAULT_FONT)
            .to_string();
        let font_size = raw["font"]["size"]
            .as_f64()
            .map_or(theme::DEFAULT_SIZE, |s| s as f32)
            .clamp(8.0, 32.0);
        let intra_pane_move = raw["intra_pane_move"].as_bool().unwrap_or(false);
        let drives_in_toolbar = raw["drives_in_toolbar"].as_bool().unwrap_or(true);
        let pane_drag_drop = raw["pane_drag_drop"].as_bool().unwrap_or(false);
        let search_links = raw["search_links"].as_bool().unwrap_or(false);
        let drive_dirs = raw["drive_dirs"]
            .as_object()
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| Some((k.clone(), PathBuf::from(v.as_str()?))))
                    .collect()
            })
            .unwrap_or_default();
        let w = &raw["window"];
        let int = |key: &str| w[key].as_i64().and_then(|v| i32::try_from(v).ok());
        let size = |key: &str| {
            w[key]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| v >= 100)
        };
        let window = match (int("x"), int("y"), size("width"), size("height")) {
            (Some(x), Some(y), Some(width), Some(height)) => Some(Placement {
                x,
                y,
                width,
                height,
                maximized: w["maximized"].as_bool().unwrap_or(false),
            }),
            _ => None,
        };
        let agent = &raw["agent"];
        let agent_enabled = agent["cli"].as_str() != Some("none");
        let agent_path = agent["path"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from);
        let agent_panes = agent["panes"].as_bool().unwrap_or(false);
        let agent_access = agent["access"]
            .as_str()
            .and_then(agent::Access::from_key)
            .unwrap_or(agent::Access::Folder);
        let agent_folders = agent["folders"]
            .as_array()
            .map(|dirs| {
                dirs.iter()
                    .filter_map(Value::as_str)
                    .map(PathBuf::from)
                    .collect()
            })
            .unwrap_or_default();
        let agent_memory_approved = agent["memory"].as_str().map(str::to_string);
        Self {
            file,
            saved_settings: Value::Null,
            notice: None,
            blocked: false,
            places,
            bookmarks,
            split,
            split3_columns,
            split3_rows,
            split4,
            agent_split,
            show_hidden,
            panes,
            three_columns,
            columns,
            start,
            opacity,
            colors,
            extension_colors,
            font_family,
            font_size,
            search_links,
            duplicates_exact: raw["duplicates_exact"].as_bool().unwrap_or(false),
            pane_drag_drop,
            intra_pane_move,
            drives_in_toolbar,
            drive_dirs,
            window,
            agent_enabled,
            agent_path,
            agent_access,
            agent_folders,
            agent_panes,
            agent_memory_approved,
        }
    }
    /// The agent's memory beside the settings, in a folder of its own: the agent may write
    /// there in every mode, and nowhere else near the settings.
    pub fn agent_memory(&self) -> PathBuf {
        self.file.with_file_name("agent").join("memory.md")
    }
    pub fn default_colors() -> Vec<slint::Color> {
        theme::BASE
            .iter()
            .map(|(_, _, d)| theme::parse(d).unwrap())
            .collect()
    }
    pub fn default_extension_colors() -> Vec<(String, slint::Color)> {
        default_extensions()
    }
    /// The folder place `index` opens: the user's setting, else the Windows default.
    pub fn place(&self, index: usize) -> Option<PathBuf> {
        self.places[index].clone().or_else(|| known_folder(index))
    }
    fn settings(&self) -> Value {
        let mut settings = json!({});
        let mut places = serde_json::Map::new();
        for (key, place) in PLACES.iter().zip(&self.places) {
            if let Some(path) = place {
                places.insert(key.to_string(), json!(path.to_string_lossy()));
            }
        }
        settings["places"] = Value::Object(places);
        let round = |v: f32| (v as f64 * 1000.0).round() / 1000.0;
        settings["split"] = json!(round(self.split));
        settings["split3_columns"] = json!(self.split3_columns.map(round));
        settings["split3_rows"] = json!(self.split3_rows.map(round));
        settings["split4"] = json!(self.split4.map(round));
        settings["agent_split"] = json!(round(self.agent_split));
        settings["show_hidden"] = json!(self.show_hidden);
        settings["panes"] = json!(self.panes);
        settings["three_columns"] = json!(self.three_columns);
        settings["columns"] = Value::Object(
            COLUMNS
                .iter()
                .zip(self.columns)
                .map(|(k, v)| (k.to_string(), json!(v)))
                .collect(),
        );
        let mut start = serde_json::Map::new();
        for (side, path) in ["left", "right"].iter().zip(&self.start) {
            if let Some(path) = path {
                start.insert(side.to_string(), json!(path.to_string_lossy()));
            }
        }
        settings["start"] = Value::Object(start);
        settings["opacity"] = json!((self.opacity as f64 * 100.0).round() / 100.0);
        // Only what differs from the defaults, so improved defaults still reach old configs.
        let mut colors = serde_json::Map::new();
        for ((key, _, default), color) in theme::BASE.iter().zip(&self.colors) {
            if theme::parse(default) != Some(*color) {
                colors.insert(key.to_string(), json!(theme::hex(*color)));
            }
        }
        settings["colors"] = Value::Object(colors);
        if self.extension_colors != default_extensions() {
            settings["ext_colors"] = Value::Array(
                self.extension_colors
                    .iter()
                    .map(|(e, c)| json!({ "exts": e, "color": theme::hex(*c) }))
                    .collect(),
            );
        }
        settings["font"] = json!({ "family": self.font_family, "size": self.font_size });
        settings["intra_pane_move"] = json!(self.intra_pane_move);
        settings["drives_in_toolbar"] = json!(self.drives_in_toolbar);
        settings["pane_drag_drop"] = json!(self.pane_drag_drop);
        settings["search_links"] = json!(self.search_links);
        settings["duplicates_exact"] = json!(self.duplicates_exact);
        settings["drive_dirs"] = Value::Object(
            self.drive_dirs
                .iter()
                .map(|(k, v)| (k.clone(), json!(v.to_string_lossy())))
                .collect(),
        );
        if let Some(w) = self.window {
            settings["window"] = json!({ "x": w.x, "y": w.y, "width": w.width, "height": w.height, "maximized": w.maximized });
        }
        // Only Codex so far; "cli" names the CLI the other keys are for, or "none".
        settings["agent"] = json!({
            "cli": if self.agent_enabled { "codex" } else { "none" },
            "path": self.agent_path.as_ref().map_or(String::new(), |p| p.to_string_lossy().into_owned()),
            "access": self.agent_access.key(),
            "folders": self.agent_folders.iter().map(|d| d.to_string_lossy()).collect::<Vec<_>>(),
            "panes": self.agent_panes,
        });
        if let Some(memory) = &self.agent_memory_approved {
            settings["agent"]["memory"] = json!(memory);
        }
        settings["bookmarks"] = bookmark_settings(&self.bookmarks);
        settings
    }

    pub fn save(&mut self) -> Result<(), String> {
        if self.blocked {
            return Err("起動時に設定ファイルを読めなかったため、上書きしません".into());
        }
        let mut current = self.settings();
        let _lock = lock_settings(&self.file).map_err(|e| e.to_string())?;
        let mut latest: Value = match fs::read(&self.file) {
            Ok(bytes) => parse_settings(&bytes).map_err(|e| e.to_string())?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => json!({}),
            Err(e) => return Err(e.to_string()),
        };
        let latest = latest
            .as_object_mut()
            .ok_or("設定ファイルが JSON オブジェクトではありません")?;
        let before = self.saved_settings.as_object().unwrap();
        let after = current.as_object().unwrap();
        for key in before
            .keys()
            .chain(after.keys().filter(|key| !before.contains_key(*key)))
        {
            let old = before.get(key);
            let new = after.get(key);
            if old == new {
                continue;
            }
            match key.as_str() {
                // Keep placement as one snapshot without dropping newer fields.
                "window" if let Some(Value::Object(placement)) = new => {
                    if let Some(Value::Object(window)) = latest.get_mut(key) {
                        window.extend(placement.clone());
                    } else {
                        latest.insert(key.clone(), Value::Object(placement.clone()));
                    }
                }
                // These objects contain independently editable settings.
                "places" | "start" | "columns" | "colors" | "font" | "agent" | "drive_dirs" => {
                    let old = old.and_then(Value::as_object).unwrap();
                    let new = new.and_then(Value::as_object).unwrap();
                    let entry = latest.entry(key.clone()).or_insert_with(|| json!({}));
                    if !entry.is_object() {
                        *entry = json!({});
                    }
                    let target = entry.as_object_mut().unwrap();
                    for field in old
                        .keys()
                        .chain(new.keys().filter(|field| !old.contains_key(*field)))
                    {
                        if old.get(field) != new.get(field) {
                            match new.get(field) {
                                Some(value) => {
                                    let mut value = value.clone();
                                    if key == "agent"
                                        && field == "folders"
                                        && let Some(existing) = target.get(field)
                                    {
                                        value.as_array_mut().unwrap().extend(
                                            unreadable_items(existing, Value::is_string).cloned(),
                                        );
                                    }
                                    target.insert(field.clone(), value);
                                }
                                None => {
                                    target.remove(field);
                                }
                            }
                        }
                    }
                }
                "ext_colors" => {
                    let invalid: Vec<_> = latest
                        .get(key)
                        .into_iter()
                        .flat_map(|value| unreadable_items(value, is_extension_color))
                        .cloned()
                        .collect();
                    if invalid.is_empty() && new.is_none() {
                        latest.remove(key);
                    } else {
                        let mut rules = new.and_then(Value::as_array).cloned().unwrap_or_else(|| {
                            default_extensions().into_iter()
                                .map(|(ext, color)| json!({"exts": ext, "color": theme::hex(color)}))
                                .collect()
                        });
                        rules.extend(invalid);
                        latest.insert(key.clone(), Value::Array(rules));
                    }
                }
                "bookmarks" => {
                    let entry = latest.entry(key.clone()).or_insert_with(|| json!([]));
                    merge_bookmarks(
                        entry,
                        old.and_then(Value::as_array).unwrap(),
                        new.and_then(Value::as_array).unwrap(),
                    )?;
                }
                "show_hidden" => {
                    let old = hidden_flags(old.unwrap());
                    let new = hidden_flags(new.unwrap());
                    let mut flags = latest.get(key).map_or([false; 4], hidden_flags);
                    for i in 0..flags.len() {
                        if old[i] != new[i] {
                            flags[i] = new[i];
                        }
                    }
                    latest.insert(key.clone(), json!(flags));
                }
                _ => match new {
                    Some(value) => {
                        latest.insert(key.clone(), value.clone());
                    }
                    None => {
                        latest.remove(key);
                    }
                },
            }
        }
        let text = serde_json::to_string_pretty(latest).map_err(|e| e.to_string())?;
        // A previous process may have left a file with the same PID.
        let mut suffix = 0;
        let (temp, mut output) = loop {
            let pid = std::process::id();
            let extension = if suffix == 0 {
                format!("json.{pid}.tmp")
            } else {
                format!("json.{pid}-{suffix}.tmp")
            };
            let temp = self.file.with_extension(extension);
            match fs::File::create_new(&temp) {
                Ok(file) => break (temp, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => suffix += 1,
                Err(e) => return Err(e.to_string()),
            }
        };
        let result = (|| -> io::Result<()> {
            let written = io::Write::write_all(&mut output, text.as_bytes());
            drop(output);
            written?;
            // A scanner or indexer may hold the file for a moment: retry briefly.
            for _ in 0..20 {
                if fs::rename(&temp, &self.file).is_ok() {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            fs::rename(&temp, &self.file)
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(&temp);
            return Err(e.to_string());
        }
        self.bookmarks = read_bookmarks(latest.get("bookmarks"));
        current["bookmarks"] = bookmark_settings(&self.bookmarks);
        self.saved_settings = current;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn save_preserves_existing_temporary_files() {
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("enyfile-config-temp-{pid}"));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.json");
        let old = file.with_extension(format!("json.{pid}.tmp"));
        fs::write(&old, b"keep").unwrap();
        let mut config = Config::load(file.clone());
        config.save().unwrap();
        assert!(
            parse_settings(&fs::read(file).unwrap())
                .unwrap()
                .is_object()
        );
        assert_eq!(fs::read(old).unwrap(), b"keep");
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn broken_files_with_the_same_timestamp_are_both_preserved() {
        let dir =
            std::env::temp_dir().join(format!("enyfile-broken-collision-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.json");
        let stamp = "20261201-010203";
        for contents in [b"{broken first".as_slice(), b"{broken second"] {
            fs::write(&file, contents).unwrap();
            let config = Config::load_with_stamp(file.clone(), || stamp.into());
            assert!(!config.blocked, "{:?}", config.notice);
            assert!(!file.exists());
        }
        assert_eq!(
            fs::read(file.with_extension(format!("json.broken-{stamp}"))).unwrap(),
            b"{broken first"
        );
        assert_eq!(
            fs::read(file.with_extension(format!("json.broken-{stamp}-2"))).unwrap(),
            b"{broken second"
        );
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn broken_file_is_set_aside_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("enyfile-broken-{}", std::process::id()));
        let file = dir.join("config.json");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, r#"{ "bookmarks": [ { "name": "途中で切れ"#).unwrap();
        let mut config = Config::load(file.clone());
        assert!(
            config.notice.as_deref().is_some_and(|n| n.contains("退避")),
            "{:?}",
            config.notice
        );
        let aside: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            aside.iter().any(|n| n.starts_with("config.json.broken-")),
            "{aside:?}"
        );
        assert!(!file.exists(), "the broken file is moved, not copied");
        config.save().unwrap();
        assert!(
            Config::load(file.clone()).notice.is_none(),
            "the next start reads the new file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn bom_and_unreadable_bookmarks_survive_concurrent_additions() {
        let dir = std::env::temp_dir().join(format!("enyfile-config-bom-{}", std::process::id()));
        let file = dir.join("config.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, b"\xef\xbb\xbf{\"bookmarks\":[{\"name\":42}]}").unwrap();
        let mut first = Config::load(file.clone());
        let mut second = Config::load(file.clone());
        assert!(
            first
                .notice
                .as_deref()
                .is_some_and(|msg| msg.contains("ブックマーク"))
        );
        for (config, name) in [(&mut first, "First"), (&mut second, "Second")] {
            config.bookmarks.push(Bookmark {
                name: name.into(),
                path: name.into(),
            });
            config.save().unwrap();
        }
        let latest = Config::load(file.clone());
        assert_eq!(second.bookmarks, latest.bookmarks);
        let names: Vec<_> = second.bookmarks.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["First", "Second"]);

        // A custom property on a retained bookmark survives the subsequent edits.
        let mut raw = parse_settings(&fs::read(&file).unwrap()).unwrap();
        let retained = raw["bookmarks"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["name"] == "First")
            .unwrap();
        retained["custom"] = json!(true);
        fs::write(&file, raw.to_string()).unwrap();

        second.bookmarks[1].name = "Renamed".into();
        second.save().unwrap();
        second.bookmarks.swap(0, 1);
        second.save().unwrap();
        let latest = Config::load(file.clone());
        assert_eq!(second.bookmarks, latest.bookmarks);
        let names: Vec<_> = latest.bookmarks.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["Renamed", "First"]);

        let raw = parse_settings(&fs::read(&file).unwrap()).unwrap();
        assert!(
            raw["bookmarks"]
                .as_array()
                .unwrap()
                .contains(&json!({"name": 42}))
        );
        assert_eq!(raw["bookmarks"][1]["custom"], true);

        let baseline = second.saved_settings.clone();
        second.bookmarks[0].name = "Unsaved".into();
        fs::write(&file, "{invalid").unwrap();
        assert!(second.save().is_err());
        assert_eq!(second.bookmarks[0].name, "Unsaved");
        assert_eq!(second.saved_settings, baseline);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_instances_save_only_their_changes() {
        let dir = std::env::temp_dir().join(format!("enyfile-config-merge-{}", std::process::id()));
        let file = dir.join("config.json");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &file,
            r#"{"agent":{"other":true},"places":{"desktop":"D:/Desktop"},"theme":"dark"}"#,
        )
        .unwrap();

        let mut first = Config::load(file.clone());
        let mut second = Config::load(file.clone());
        first.agent_memory_approved = Some("approved".into());
        first.places[0] = None;
        first.opacity = 0.75;
        first.show_hidden[0] = true;
        first.save().unwrap();

        second.agent_enabled = false;
        second.places[4] = Some("D:/Music".into());
        second.opacity = 0.8;
        second.show_hidden[1] = true;
        second.bookmarks.push(Bookmark {
            name: "Music".into(),
            path: "D:/Music".into(),
        });
        second.save().unwrap();

        first.search_links = true;
        first.save().unwrap();
        let latest = Config::load(file.clone());
        assert_eq!(latest.opacity, 0.8);
        assert_eq!(latest.show_hidden, [true, true, false, false]);
        assert!(latest.search_links);
        assert!(!latest.agent_enabled);
        assert_eq!(latest.agent_memory_approved.as_deref(), Some("approved"));
        assert_eq!(latest.places[0], None);
        assert_eq!(latest.places[4], Some("D:/Music".into()));
        assert_eq!(latest.bookmarks, second.bookmarks);
        let raw: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(raw["agent"]["other"], true);
        assert_eq!(raw["theme"], "dark");

        fs::write(&file, "{invalid").unwrap();
        second.opacity = 0.9;
        assert!(second.save().is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{invalid");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn roundtrip_keeps_unknown_keys_and_defaults() {
        let dir = std::env::temp_dir().join(format!("enyfile-config-{}", std::process::id()));
        let file = dir.join("config.json");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &file,
            r#"{ "theme": "dark", "window": { "future": 42 }, "places": { "music": "D:\\曲" }, "bookmarks": [ { "name": "作業", "path": "D:\\Work" } ] }"#,
        )
        .unwrap();
        let mut config = Config::load(file.clone());
        assert_eq!(config.place(4), Some(PathBuf::from(r"D:\曲")));
        assert!(
            config.places[0].is_none() && config.place(0).is_some(),
            "desktop falls back to the known folder"
        );
        assert_eq!(
            config.bookmarks,
            [Bookmark {
                name: "作業".into(),
                path: r"D:\Work".into()
            }]
        );
        assert_eq!(config.split, 0.5);
        assert!(!config.intra_pane_move);
        config.intra_pane_move = true;
        assert!(config.drives_in_toolbar);
        config.drives_in_toolbar = false;
        assert!(!config.pane_drag_drop);
        config.pane_drag_drop = true;
        config.bookmarks.push(Bookmark {
            name: "x".into(),
            path: r"C:\x".into(),
        });
        config.places[2] = Some(r"E:\写真".into());
        config.split = 0.3;
        config.save().unwrap();
        let again = Config::load(file.clone());
        assert_eq!(again.bookmarks.len(), 2);
        assert!(!again.drives_in_toolbar);
        assert!(again.pane_drag_drop);
        assert!(again.intra_pane_move);
        let raw: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(raw["theme"], "dark");
        assert!(
            raw["places"].get("desktop").is_none(),
            "defaults are not written"
        );
        assert_eq!(again.place(2), Some(PathBuf::from(r"E:\写真")));
        assert_eq!(again.place(4), Some(PathBuf::from(r"D:\曲")));
        assert!((again.split - 0.3).abs() < 1e-6);
        assert_eq!(again.window, None);
        let mut config = again;
        let placement = Placement {
            x: -1900,
            y: 40,
            width: 1200,
            height: 700,
            maximized: true,
        };
        config.window = Some(placement);
        config.save().unwrap();
        assert_eq!(Config::load(file.clone()).window, Some(placement));
        assert_eq!(
            parse_settings(&fs::read(&file).unwrap()).unwrap()["window"]["future"],
            42
        );
        assert_eq!(
            config.agent_access,
            agent::Access::Folder,
            "the narrowest mode by default"
        );
        assert!(!config.agent_panes, "other panes are read-only by default");
        assert!(config.agent_enabled, "Codex by default");
        config.agent_enabled = false;
        config.agent_panes = true;
        config.agent_access = agent::Access::Extra;
        config.agent_folders = vec![r"H:\写真".into()];
        assert_eq!(config.agent_memory_approved, None);
        config.agent_memory_approved = Some("- 常に日本語で\r\n".into());
        config.save().unwrap();
        let again = Config::load(file.clone());
        assert_eq!(
            (
                again.agent_access,
                again.agent_folders.clone(),
                again.agent_path.clone()
            ),
            (agent::Access::Extra, vec![PathBuf::from(r"H:\写真")], None)
        );
        assert!(again.agent_panes);
        assert_eq!(
            again.agent_memory_approved.as_deref(),
            Some("- 常に日本語で\r\n"),
            "the accepted memory is kept as is"
        );
        assert!(!again.agent_enabled, "turned off stays off");
        assert_eq!(again.agent_memory(), dir.join("agent").join("memory.md"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
