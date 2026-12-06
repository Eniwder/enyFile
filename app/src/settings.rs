//! The settings dialog, colors and font, bookmarks, and keeping the config on disk.
use super::*;
use crate::pathinput::Draft;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum FolderTarget {
    Place(usize),
    Bookmark(usize),
    AgentFolders,
}

pub(super) struct FolderPick {
    target: FolderTarget,
    session: u64,
    request: u64,
}

#[derive(Default)]
pub(super) struct FolderPicks {
    session: u64,
    open: bool,
    next_request: u64,
    latest: HashMap<FolderTarget, u64>,
}

impl FolderPicks {
    fn open(&mut self) {
        self.session += 1;
        self.open = true;
        self.latest.clear();
    }

    fn close(&mut self) {
        self.open = false;
        self.latest.clear();
    }

    fn request(&mut self, target: FolderTarget) -> Option<FolderPick> {
        if !self.open {
            return None;
        }
        self.next_request += 1;
        let request = self.next_request;
        self.latest.insert(target, request);
        Some(FolderPick {
            target,
            session: self.session,
            request,
        })
    }

    fn accept(&mut self, pick: &FolderPick) -> bool {
        if !self.open
            || pick.session != self.session
            || self.latest.get(&pick.target) != Some(&pick.request)
        {
            return false;
        }
        self.latest.remove(&pick.target);
        true
    }
}

pub(super) struct BookmarkDraft {
    id: usize,
    name: String,
    path: Draft,
}

fn pick_folder(picks: &mut FolderPicks, target: FolderTarget, start: Option<PathBuf>) {
    let Some(pick) = picks.request(target) else {
        return;
    };
    std::thread::spawn(move || {
        if let Some(path) = shell::pick_folder(start.as_deref()) {
            post(Reply::Picked(pick, path));
        }
    });
}

fn apply_bookmark_pick(rows: &mut [BookmarkDraft], id: usize, path: PathBuf) -> Option<usize> {
    let index = rows.iter().position(|row| row.id == id)?;
    rows[index].path = Draft::Saved(Some(path));
    Some(index)
}

impl Controller {
    /// Settings dialog (File > 設定): edits a copy of the places until saved.
    pub(super) fn open_settings(&mut self) {
        self.settings_picks.open();
        let [desktop, documents, pictures, videos, music] = self.config.places.clone();
        let [left, right] = self.config.start.clone();
        self.settings =
            [desktop, documents, pictures, videos, music, left, right].map(Draft::Saved);
        self.settings_rows();
        self.settings_colors = self.config.colors.clone();
        self.settings_ext = self.config.extension_colors.clone();
        self.settings_font = (self.config.font_family.clone(), self.config.font_size);
        self.settings_color_rows();
        if let Some(ui) = self.ui.upgrade() {
            self.font_filter("", "");
            ui.set_settings_font_family(self.settings_font.0.clone().into());
            ui.set_settings_font_size(self.settings_font.1.round() as i32);
            ui.set_settings_opacity((self.config.opacity * 100.0).round() as i32);
            ui.set_settings_intra_pane_move(self.config.intra_pane_move);
            ui.set_settings_pane_drag_drop(self.config.pane_drag_drop);
            ui.set_settings_drives_in_toolbar(self.config.drives_in_toolbar);
            ui.set_settings_search_links(self.config.search_links);
            ui.set_settings_duplicates_exact(i32::from(self.config.duplicates_exact));
            ui.set_settings_agent_cli(if self.config.agent_enabled { 0 } else { 1 });
            ui.set_settings_agent_path(
                self.config
                    .agent_path
                    .as_deref()
                    .map_or_else(String::new, pathinput::display)
                    .into(),
            );
            let access = agent::Access::ALL
                .iter()
                .position(|a| *a == self.config.agent_access)
                .unwrap_or(0);
            ui.set_settings_agent_access(access as i32);
            ui.set_settings_agent_panes(self.config.agent_panes);
            ui.set_settings_agent_memory(pathinput::display(&self.config.agent_memory()).into());
            ui.set_settings_agent_detected("空欄: 自動で検出".into());
        }
        self.settings_agent_folders = self.config.agent_folders.clone();
        self.settings_agent_rows();
        // Turned off: not even looked for.
        if self.config.agent_enabled {
            // Looking along PATH can touch slow drives: off the UI thread.
            std::thread::spawn(|| {
                post(Reply::AgentFound(match agent::locate(None) {
                    Ok(program) => format!("空欄: 自動で検出（{}）", pathinput::display(&program)),
                    Err(_) => {
                        "空欄: 自動で検出（今は見つかりません。codex.exe の場所を入力できます）"
                            .into()
                    }
                }));
            });
        }
        if let Some(ui) = self.ui.upgrade() {
            ui.set_settings_open(true);
            ui.invoke_focus_settings();
        }
        self.apply_opacity();
    }
    /// Rebuilds the rows, so edited fields show new values (browse / reset).
    pub(super) fn settings_rows(&self) {
        let labels = [
            "デスクトップ",
            "ドキュメント",
            "画像",
            "動画",
            "音楽",
            "起動時の左",
            "起動時の右",
        ];
        let sandbox = sandbox_dir();
        let rows: Vec<PlaceRow> = (0..7)
            .map(|i| PlaceRow {
                label: labels[i].into(),
                value: self.settings[i].text().into(),
                fallback: match (i, &sandbox) {
                    (5, Some(d)) => pathinput::display(&d.join("left")),
                    (6, Some(d)) => pathinput::display(&d.join("right")),
                    // Released builds start at the Desktop / Documents (see `default_start`).
                    (5 | 6, None) => config::known_folder(i - 5)
                        .as_deref()
                        .map_or_else(String::new, pathinput::display),
                    _ => config::known_folder(i)
                        .as_deref()
                        .map_or_else(String::new, pathinput::display),
                }
                .into(),
            })
            .collect();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_settings_places(ModelRc::new(slint::VecModel::from(rows)));
        }
    }
    pub(super) fn setting_edited(&mut self, i: usize, text: &str) {
        self.settings_picks.latest.remove(&FolderTarget::Place(i));
        self.settings[i] = Draft::Edited(text.to_string());
    }
    pub(super) fn setting_reset(&mut self, i: usize) {
        self.settings_picks.latest.remove(&FolderTarget::Place(i));
        self.settings[i] = Draft::default();
        self.settings_rows();
    }
    /// The Windows folder picker runs on its own thread so the window keeps responding.
    pub(super) fn setting_browse(&mut self, i: usize) {
        let start = match self.settings[i].path() {
            Ok(path) => path.or_else(|| if i < 5 { config::known_folder(i) } else { None }),
            Err(error) => return self.fail(error),
        };
        pick_folder(&mut self.settings_picks, FolderTarget::Place(i), start);
    }
    pub(super) fn font_filter(&self, query: &str, selected: &str) -> i32 {
        let Some(ui) = self.ui.upgrade() else {
            return 0;
        };
        let fonts = theme::filter_fonts(&theme::font_families(), query);
        let selected = selected.to_lowercase();
        let index = fonts
            .iter()
            .position(|font| font.to_lowercase() == selected)
            .unwrap_or(0);
        let fonts: Vec<slint::SharedString> = fonts.into_iter().map(Into::into).collect();
        ui.set_fonts(ModelRc::new(slint::VecModel::from(fonts)));
        index as i32
    }

    /// Copies colors, extension colors and font from the config into the UI.
    pub(super) fn apply_appearance(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let theme = ui.global::<Theme>();
        for ((key, _, _), color) in theme::BASE.iter().zip(&self.config.colors) {
            let color = *color;
            match *key {
                "pane" => theme.set_pane(color),
                "text" => theme.set_text(color),
                "folder-text" => theme.set_folder_text(color),
                "drive-text" => theme.set_drive_text(color),
                "drive-used-bg" => theme.set_drive_used_bg(color),
                "readonly-text" => theme.set_readonly_text(color),
                "hidden-text" => theme.set_hidden_text(color),
                "size-text" => theme.set_size_text(color),
                "time-text" => theme.set_time_text(color),
                "attr-text" => theme.set_attr_text(color),
                "diff-add-bg" => theme.set_diff_add_bg(color),
                "diff-del-bg" => theme.set_diff_del_bg(color),
                "diff-change-bg" => theme.set_diff_change_bg(color),
                "selected-text" => theme.set_selected_text(color),
                "cursor-text" => theme.set_cursor_text(color),
                "cursor-selected-bg" => theme.set_cursor_selected_bg(color),
                "cursor-inactive-bg" => theme.set_cursor_inactive_bg(color),
                "cursor-inactive-line" => theme.set_cursor_inactive_line(color),
                "dim" => theme.set_dim(color),
                "border" => theme.set_border(color),
                "dialog" => theme.set_dialog(color),
                "kind" => theme.set_kind(color),
                "selected-bg" => theme.set_selected_bg(color),
                "cursor-bg" => theme.set_cursor_bg(color),
                "accent" => theme.set_accent(color),
                "chrome" => theme.set_chrome(color),
                "bar" => theme.set_bar(color),
                _ => {}
            }
        }
        ui.set_font_family(self.config.font_family.clone().into());
        ui.set_font_size(self.config.font_size);
        let map = Arc::new(theme::extension_map(&self.config.extension_colors));
        for pane in &self.panes {
            *pane.model.ext_colors.borrow_mut() = map.clone();
            pane.model.notify.reset();
        }
    }
    pub(super) fn settings_color_rows(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let base: Vec<ColorRow> = theme::BASE
            .iter()
            .zip(&self.settings_colors)
            .map(|((_, label, _), color)| ColorRow {
                label: (*label).into(),
                color: *color,
                r: color.red() as i32,
                g: color.green() as i32,
                b: color.blue() as i32,
            })
            .collect();
        let ext: Vec<ExtRow> = self
            .settings_ext
            .iter()
            .map(|(exts, color)| ExtRow {
                exts: exts.clone().into(),
                color: *color,
                r: color.red() as i32,
                g: color.green() as i32,
                b: color.blue() as i32,
            })
            .collect();
        ui.set_settings_colors(ModelRc::new(slint::VecModel::from(base)));
        ui.set_settings_ext(ModelRc::new(slint::VecModel::from(ext)));
    }
    pub(super) fn color_base(&mut self, i: usize, color: slint::Color) {
        if let Some(c) = self.settings_colors.get_mut(i) {
            *c = color;
        }
        self.settings_color_rows();
    }
    /// `i` out of range adds a rule.
    pub(super) fn color_ext(&mut self, i: usize, exts: &str, color: slint::Color) {
        let exts = theme::split_extensions(exts)
            .iter()
            .map(|e| e.to_uppercase())
            .collect::<Vec<_>>()
            .join(";");
        if exts.is_empty() {
            self.message("拡張子を入力してください");
            return;
        }
        match self.settings_ext.get_mut(i) {
            Some(rule) => *rule = (exts, color),
            None => self.settings_ext.push((exts, color)),
        }
        self.settings_color_rows();
    }
    pub(super) fn color_ext_delete(&mut self, i: usize) {
        if i < self.settings_ext.len() {
            self.settings_ext.remove(i);
        }
        self.settings_color_rows();
    }
    pub(super) fn colors_reset(&mut self) {
        self.settings_colors = config::Config::default_colors();
        self.settings_ext = config::Config::default_extension_colors();
        self.settings_color_rows();
    }
    pub(super) fn font_set(&mut self, family: &str, size: f32) {
        if !family.trim().is_empty() {
            self.settings_font = (family.trim().to_string(), size.clamp(8.0, 32.0));
        }
    }
    pub(super) fn settings_done(&mut self, save: bool) {
        if save {
            let mut paths = [const { None }; 7];
            for (path, draft) in paths.iter_mut().zip(&self.settings) {
                *path = match draft.path() {
                    Ok(path) => path,
                    Err(error) => return self.fail(error),
                };
            }
            let ui = self.ui.upgrade();
            let program = if let Some(ui) = &ui {
                let text = ui.get_settings_agent_path();
                let saved = self.config.agent_path.as_deref();
                if saved.is_some_and(|p| text.as_str() == pathinput::display(p)) {
                    self.config.agent_path.clone()
                } else {
                    match pathinput::literal(&text) {
                        Ok(path) => path,
                        Err(error) => return self.fail(error),
                    }
                }
            } else {
                self.config.agent_path.clone()
            };
            let [desktop, documents, pictures, videos, music, left, right] = paths;
            self.config.places = [desktop, documents, pictures, videos, music];
            self.config.start = [left, right];
            if let Some(ui) = ui {
                self.config.intra_pane_move = ui.get_settings_intra_pane_move();
                self.config.pane_drag_drop = ui.get_settings_pane_drag_drop();
                let drives_in_toolbar = ui.get_settings_drives_in_toolbar();
                if self.config.drives_in_toolbar != drives_in_toolbar {
                    self.config.drives_in_toolbar = drives_in_toolbar;
                    self.set_drives(self.drives.clone());
                    for pane in 0..self.panes.len() {
                        self.paint(pane);
                    }
                }
                self.config.opacity = ui.get_settings_opacity() as f32 / 100.0;
                self.config.duplicates_exact = ui.get_settings_duplicates_exact() == 1;
                let follow = ui.get_settings_search_links();
                if follow != self.config.search_links {
                    self.config.search_links = follow;
                    // The next search walks again; results on screen keep theirs until F5.
                    for pane in &mut self.panes {
                        if pane.found.is_none() {
                            pane.finder = None;
                        }
                    }
                }
                let access = ui.get_settings_agent_access().clamp(0, 2) as usize;
                self.config.agent_access = agent::Access::ALL[access];
                self.config.agent_folders = self.settings_agent_folders.clone();
                self.config.agent_panes = ui.get_settings_agent_panes();
                let enabled = ui.get_settings_agent_cli() == 0;
                let cli_changed =
                    program != self.config.agent_path || enabled != self.config.agent_enabled;
                self.config.agent_path = program;
                self.config.agent_enabled = enabled;
                if cli_changed {
                    self.agent.invalidate_version();
                    self.agent_version();
                }
                ui.set_agent_enabled(self.config.agent_enabled);
                if !self.config.agent_enabled {
                    // Off means off now: no run goes on behind a closed panel.
                    self.agent_cancel();
                    if ui.get_agent_open() {
                        self.close_agent();
                    }
                }
                self.sync_agent();
            }
            self.config.colors = self.settings_colors.clone();
            self.config.extension_colors = self.settings_ext.clone();
            (self.config.font_family, self.config.font_size) = self.settings_font.clone();
            self.apply_appearance();
            match self.save_config() {
                Ok(()) => self.message("設定を保存しました"),
                Err(e) => self.fail(format!("設定を保存できません: {e}")),
            }
        }
        self.settings_picks.close();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_settings_open(false);
            ui.invoke_focus_pane(self.active as i32);
        }
        self.apply_opacity();
    }
    /// A splitter was released: keep every layout's positions.
    pub(super) fn layout_committed(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        self.config.split = ui.get_split().clamp(0.15, 0.85);
        self.config.split3_columns = [ui.get_col_a(), ui.get_col_b()];
        self.config.split3_rows = [ui.get_row_a(), ui.get_row_b()];
        self.config.split4 = [ui.get_quad_x(), ui.get_quad_y()];
        self.config.agent_split = ui.get_agent_split().clamp(0.1, 0.85);
        if let Err(e) = self.save_config() {
            self.fail(format!("設定を保存できません: {e}"));
        }
    }
    pub(super) fn sync_bookmarks(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let rows: Vec<BookmarkRow> = self
                .config
                .bookmarks
                .iter()
                .map(|b| BookmarkRow {
                    name: b.name.clone().into(),
                    path: b.path.to_string_lossy().into_owned().into(),
                })
                .collect();
            ui.set_bookmarks(ModelRc::new(slint::VecModel::from(rows)));
        }
    }
    /// The window is closing: keep its placement for the next start. While maximized the
    /// restored rectangle is unknown, so the previous one is kept.
    pub(super) fn remember_window(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let window = ui.window();
        if window.is_minimized() {
            return;
        }
        let placement = if window.is_maximized() {
            match self.config.window {
                Some(previous) => config::Placement {
                    maximized: true,
                    ..previous
                },
                None => return,
            }
        } else {
            let (position, size) = (window.position(), window.size());
            config::Placement {
                x: position.x,
                y: position.y,
                width: size.width,
                height: size.height,
                maximized: false,
            }
        };
        if self.config.window != Some(placement) {
            self.config.window = Some(placement);
        }
    }
    pub(super) fn save_config(&mut self) -> Result<(), String> {
        let result = self.config.save();
        self.sync_bookmarks();
        result
    }
    pub(super) fn open_bookmark(&mut self, i: usize) {
        if let Some(b) = self.config.bookmarks.get(i) {
            let path = b.path.clone();
            self.navigate(self.active, path, Mode::New(None));
        }
    }
    /// The active pane's folder, named after its last part.
    fn current_bookmark(&mut self) -> Option<config::Bookmark> {
        // The saved path has no `\\?\`, so it must still name this folder without it.
        let dir = match shell::os_path(&self.data(self.active).dir) {
            Ok(dir) => dir,
            Err(e) => {
                self.fail(e);
                return None;
            }
        };
        if dir.as_os_str().is_empty() {
            return None;
        }
        let name = dir
            .file_name()
            .map_or_else(|| display(&dir), |n| n.to_string_lossy().into_owned());
        Some(config::Bookmark { name, path: dir })
    }
    /// Adds the active pane's folder; it can be renamed or reordered in the edit dialog.
    pub(super) fn add_bookmark(&mut self) {
        let Some(bookmark) = self.current_bookmark() else {
            return;
        };
        self.message(format!("ブックマークに追加: {}", bookmark.name));
        self.config.bookmarks.push(bookmark);
        if let Err(e) = self.save_config() {
            self.fail(format!("設定を保存できません: {e}"));
        }
    }
    /// Opens the editor on a copy of every bookmark, with row `i` focused.
    pub(super) fn edit_bookmark(&mut self, i: usize) {
        self.bookmark_picks.open();
        self.bookmark_draft = self
            .config
            .bookmarks
            .iter()
            .enumerate()
            .map(|(id, b)| BookmarkDraft {
                id,
                name: b.name.clone(),
                path: Draft::Saved(Some(b.path.clone())),
            })
            .collect();
        self.next_bookmark_row = self.bookmark_draft.len();
        self.bookmark_rows(i, false);
        if let Some(ui) = self.ui.upgrade() {
            ui.set_bookmark_editing(true);
        }
        self.apply_opacity();
    }
    /// Rebuilds the editor's rows from the draft; row `focus` takes the focus (its path if
    /// `path`), and no field does when it is out of range.
    fn bookmark_rows(&self, focus: usize, path: bool) {
        let Some(ui) = self.ui.upgrade() else { return };
        let rows: Vec<BookmarkRow> = self
            .bookmark_draft
            .iter()
            .map(|row| BookmarkRow {
                name: row.name.clone().into(),
                path: row.path.text().into(),
            })
            .collect();
        ui.set_bookmark_focus_row(if focus < rows.len() { focus as i32 } else { -1 });
        ui.set_bookmark_focus_path(path);
        ui.set_bookmark_draft(ModelRc::new(slint::VecModel::from(rows)));
    }
    pub(super) fn bookmark_edited(&mut self, i: usize, path: bool, text: &str) {
        if let Some(row) = self.bookmark_draft.get_mut(i) {
            if path {
                self.bookmark_picks
                    .latest
                    .remove(&FolderTarget::Bookmark(row.id));
                row.path = Draft::Edited(text.to_string());
            } else {
                row.name = text.to_string();
            }
        }
    }
    pub(super) fn bookmark_browse(&mut self, i: usize) {
        let Some(row) = self.bookmark_draft.get(i) else {
            return;
        };
        let start = match row.path.path() {
            Ok(path) => path,
            Err(error) => return self.fail(error),
        };
        pick_folder(
            &mut self.bookmark_picks,
            FolderTarget::Bookmark(row.id),
            start,
        );
    }

    pub(super) fn folder_picked(&mut self, pick: FolderPick, path: PathBuf) {
        let picks = match pick.target {
            FolderTarget::Bookmark(_) => &mut self.bookmark_picks,
            _ => &mut self.settings_picks,
        };
        if !picks.accept(&pick) {
            return;
        }
        match pick.target {
            FolderTarget::Bookmark(id) => {
                if let Some(i) = apply_bookmark_pick(&mut self.bookmark_draft, id, path) {
                    self.bookmark_rows(i, true);
                }
            }
            FolderTarget::Place(i) => {
                self.settings[i] = Draft::Saved(Some(path));
                self.settings_rows();
            }
            FolderTarget::AgentFolders => {
                let path = shell::shell_path(&path);
                if !self.settings_agent_folders.contains(&path) {
                    self.settings_agent_folders.push(path);
                }
                self.settings_agent_rows();
            }
        }
    }
    pub(super) fn bookmark_add_current(&mut self) {
        let Some(b) = self.current_bookmark() else {
            return;
        };
        self.bookmark_draft.push(BookmarkDraft {
            id: self.next_bookmark_row,
            name: b.name,
            path: Draft::Saved(Some(b.path)),
        });
        self.next_bookmark_row += 1;
        self.bookmark_rows(self.bookmark_draft.len() - 1, false);
    }
    pub(super) fn delete_bookmark(&mut self, i: usize) {
        if i < self.bookmark_draft.len() {
            let row = self.bookmark_draft.remove(i);
            self.bookmark_picks
                .latest
                .remove(&FolderTarget::Bookmark(row.id));
            self.bookmark_rows(usize::MAX, false);
        }
    }
    /// `follow`: the moved row keeps the focus (Alt+↑↓); otherwise no field has it (▲▼).
    pub(super) fn move_bookmark(&mut self, i: usize, down: bool, follow: bool) {
        let j = if down { i + 1 } else { i.wrapping_sub(1) };
        if i < self.bookmark_draft.len() && j < self.bookmark_draft.len() {
            self.bookmark_draft.swap(i, j);
            self.bookmark_rows(if follow { j } else { usize::MAX }, false);
        }
    }
    pub(super) fn bookmark_done(&mut self, save: bool) {
        if save {
            let mut bookmarks = Vec::new();
            for (i, row) in self.bookmark_draft.iter().enumerate() {
                let name = row.name.trim();
                let path = match row.path.path() {
                    Ok(Some(path)) if !name.is_empty() => path,
                    Err(error) => {
                        self.fail(error);
                        self.bookmark_rows(i, true);
                        return;
                    }
                    _ => {
                        self.message("名前とパスを入力してください");
                        self.bookmark_rows(i, !name.is_empty());
                        return;
                    }
                };
                bookmarks.push(config::Bookmark {
                    name: name.into(),
                    path,
                });
            }
            self.config.bookmarks = bookmarks;
            match self.save_config() {
                Ok(()) => self.message("ブックマークを保存しました"),
                Err(e) => self.fail(format!("設定を保存できません: {e}")),
            }
        }
        self.bookmark_picks.close();
        self.bookmark_draft.clear();
        if let Some(ui) = self.ui.upgrade() {
            ui.set_bookmark_editing(false);
            ui.invoke_focus_pane(self.active as i32);
        }
        self.apply_opacity();
    }
    pub(super) fn settings_agent_rows(&self) {
        if let Some(ui) = self.ui.upgrade() {
            let rows: Vec<slint::SharedString> = self
                .settings_agent_folders
                .iter()
                .map(|d| pathinput::display(d).into())
                .collect();
            ui.set_settings_agent_folders(ModelRc::new(slint::VecModel::from(rows)));
        }
    }
    pub(super) fn agent_folder_add(&mut self) {
        let start = self.settings_agent_folders.last().cloned();
        pick_folder(&mut self.settings_picks, FolderTarget::AgentFolders, start);
    }
    pub(super) fn agent_folder_remove(&mut self, i: usize) {
        if i < self.settings_agent_folders.len() {
            self.settings_picks
                .latest
                .remove(&FolderTarget::AgentFolders);
            self.settings_agent_folders.remove(i);
        }
        self.settings_agent_rows();
    }
    /// The memory in the default editor for .md files (created first if missing).
    pub(super) fn agent_memory_open(&self) {
        let file = self.config.agent_memory();
        std::thread::spawn(move || {
            let result = agent::ensure_memory(&file)
                .map_err(|e| e.to_string())
                .and_then(|()| shell::open(&file));
            post(Reply::Opened(result));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_picks_are_current_for_their_target_and_edit_session() {
        let mut settings = FolderPicks::default();
        settings.open();
        let old_place = settings.request(FolderTarget::Place(0)).unwrap();
        let current_place = settings.request(FolderTarget::Place(0)).unwrap();
        let old_folders = settings.request(FolderTarget::AgentFolders).unwrap();
        let current_folders = settings.request(FolderTarget::AgentFolders).unwrap();
        assert!(settings.accept(&current_place));
        assert!(!settings.accept(&old_place));
        assert!(!settings.accept(&old_folders));
        assert!(settings.accept(&current_folders));

        let closing_pick = settings.request(FolderTarget::AgentFolders).unwrap();
        settings.close();
        assert!(!settings.accept(&closing_pick));
        settings.open();
        let reopened_pick = settings.request(FolderTarget::AgentFolders).unwrap();
        assert!(!settings.accept(&closing_pick));
        assert!(settings.accept(&reopened_pick));
    }

    #[test]
    fn bookmark_picks_follow_moved_rows_and_ignore_deleted_rows() {
        let mut rows = Vec::from([0, 1].map(|id| BookmarkDraft {
            id,
            name: id.to_string(),
            path: Draft::default(),
        }));
        let mut picks = FolderPicks::default();
        picks.open();
        let moved = picks.request(FolderTarget::Bookmark(0)).unwrap();
        let deleted = picks.request(FolderTarget::Bookmark(1)).unwrap();

        rows.swap(0, 1);
        assert!(picks.accept(&moved));
        let path = PathBuf::from(r"C:\chosen");
        assert_eq!(apply_bookmark_pick(&mut rows, 0, path.clone()), Some(1));
        assert_eq!(rows[1].path.path().unwrap(), Some(path));
        assert!(rows[0].path.path().unwrap().is_none());

        rows.remove(0);
        assert!(picks.accept(&deleted));
        assert_eq!(
            apply_bookmark_pick(&mut rows, 1, PathBuf::from(r"C:\deleted")),
            None
        );

        let old_session = picks.request(FolderTarget::Bookmark(0)).unwrap();
        picks.close();
        picks.open();
        let new_session = picks.request(FolderTarget::Bookmark(0)).unwrap();
        assert!(!picks.accept(&old_session));
        assert!(picks.accept(&new_session));
    }
}
