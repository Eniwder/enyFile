use super::{
    AgentLine, CONTROLLER, Controller, Reply, agent, display, listing, pathinput, post, shell,
    shown,
};
use slint::{Model, ModelRc};
use std::{
    path::PathBuf,
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};

/// Ctrl+I: the conversation with the agent CLI.
pub(super) struct Agent {
    /// The next request continues it; 新しい会話 forgets it.
    pub(super) session: Option<String>,
    pub(super) run: Option<agent::Run>,
    /// Events from runs left behind by 新しい会話 are ignored.
    id: u64,
    pub(super) lines: Rc<slint::VecModel<AgentLine>>,
    started: Instant,
    status: String,
    /// Requests sent this session, for ↑ / ↓ in the input; `recall` is the one shown and
    /// `draft` what was typed before going back.
    history: Vec<String>,
    recall: Option<usize>,
    draft: String,
    /// The CLI's version (Err: not found), asked when the panel first opens.
    pub(super) version: Option<Result<String, String>>,
    version_asked: bool,
    version_generation: u64,
    /// Ticks the elapsed seconds in the panel header while a run goes on.
    pub(super) clock: slint::Timer,
    /// The memory file's changed text the dialog asks about.
    memory: Option<String>,
    pub(super) reading_baseline: bool,
    restoring_memory: bool,
}
/// The panel keeps this many log lines, and ↑ goes back this many requests.
const AGENT_LINES: usize = 1000;
// Keep long individual replies, but do not retain 1000 maximum-sized JSON records.
const AGENT_LOG_BYTES: usize = 16 * 1024 * 1024;
const AGENT_HISTORY: usize = 100;

impl Agent {
    pub(super) fn new() -> Self {
        Self {
            session: None,
            run: None,
            id: 0,
            lines: Rc::new(slint::VecModel::default()),
            started: Instant::now(),
            status: String::new(),
            history: Vec::new(),
            recall: None,
            draft: String::new(),
            version: None,
            version_asked: false,
            version_generation: 0,
            clock: slint::Timer::default(),
            memory: None,
            reading_baseline: false,
            restoring_memory: false,
        }
    }
    pub(super) fn invalidate_version(&mut self) {
        self.version_generation += 1;
        self.version = None;
        self.version_asked = false;
    }

    fn request_version(&mut self, enabled: bool) -> Option<u64> {
        if !enabled || self.version_asked {
            return None;
        }
        self.version_asked = true;
        Some(self.version_generation)
    }

    fn accept_version(&mut self, generation: u64, version: Result<String, String>) -> bool {
        if generation != self.version_generation || !self.version_asked {
            return false;
        }
        self.version = Some(version);
        true
    }
}

impl Controller {
    pub(super) fn sync_agent(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let panes = if self.config.agent_panes {
            " + ほかのペイン"
        } else {
            ""
        };
        let access = match self.config.agent_access {
            agent::Access::Folder => {
                format!(
                    "書き込み: 表示中のフォルダ以下{panes} · コマンドのネット接続を許可しない設定"
                )
            }
            agent::Access::Extra => format!(
                "書き込み: 表示中のフォルダ以下{panes} + 追加{}件 · コマンドのネット接続を許可しない設定",
                self.config.agent_folders.len()
            ),
            agent::Access::Full => "制限なし（サンドボックス解除）".to_string(),
        };
        let cli = match &self.agent.version {
            Some(Ok(version)) => format!("Codex {version}"),
            Some(Err(_)) => "Codex（見つかりません）".to_string(),
            None => "Codex".to_string(),
        };
        ui.set_agent_cli(cli.into());
        // Closed panel: the history line shows that a run goes on.
        let badge = match &self.agent.run {
            Some(_) if !ui.get_agent_open() => format!(
                "エージェント実行中{}秒",
                self.agent.started.elapsed().as_secs()
            ),
            _ => String::new(),
        };
        ui.set_agent_badge(badge.into());
        ui.set_agent_access(access.into());
        ui.set_agent_danger(self.config.agent_access == agent::Access::Full);
        ui.set_agent_running(self.agent.run.is_some());
        let status = match &self.agent.run {
            Some(_) => format!(
                "{}秒  {}",
                self.agent.started.elapsed().as_secs(),
                self.agent.status
            ),
            None => self.agent.status.clone(),
        };
        ui.set_agent_status(status.into());
    }
    fn agent_line(&self, kind: agent::Kind, text: String) {
        let kind = match kind {
            agent::Kind::Step => 1,
            agent::Kind::Message => 2,
            agent::Kind::Error => 3,
            agent::Kind::Info => 4,
        };
        self.agent_push(kind, text);
    }
    pub(super) fn agent_push(&self, kind: i32, text: String) {
        let lines = &self.agent.lines;
        let mut bytes = lines.iter().map(|line| line.text.len()).sum::<usize>();
        while lines.row_count() > 0
            && (lines.row_count() >= AGENT_LINES
                || bytes.saturating_add(text.len()) > AGENT_LOG_BYTES)
        {
            bytes -= lines.row_data(0).unwrap().text.len();
            lines.remove(0);
        }
        lines.push(AgentLine {
            kind,
            text: text.trim_end().into(),
        });
    }
    /// Ctrl+I, the File menu or a double-click on the history line. Nothing when turned off.
    pub(super) fn open_agent(&mut self) {
        let Some(ui) = self.ui.upgrade() else { return };
        if !self.config.agent_enabled {
            return;
        }
        ui.set_agent_lines(ModelRc::from(self.agent.lines.clone()));
        ui.set_agent_open(true);
        self.agent_version();
        self.sync_agent();
        ui.invoke_focus_agent();
    }
    /// Ctrl+I: opens the panel, or closes it when open (Esc closes it too).
    pub(super) fn toggle_agent(&mut self) {
        if self.ui.upgrade().is_some_and(|ui| ui.get_agent_open()) {
            self.close_agent();
        } else {
            self.open_agent();
        }
    }
    /// Asks the CLI for its version once (again after the settings change its program).
    pub(super) fn agent_version(&mut self) {
        // Turned off: the CLI is never started, whatever the caller.
        let Some(generation) = self.agent.request_version(self.config.agent_enabled) else {
            return;
        };
        let program = self.config.agent_path.clone();
        std::thread::spawn(move || {
            post(Reply::AgentVersion(
                generation,
                agent::version(program.as_deref()),
            ));
        });
    }
    /// Esc or ✕: a run goes on, and the history line says so until it ends.
    pub(super) fn close_agent(&mut self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_agent_open(false);
            ui.invoke_focus_pane(self.active as i32);
        }
        self.sync_agent();
    }
    /// ↑ / ↓ in the input: earlier requests; past the newest, what was being typed.
    pub(super) fn agent_recall(&mut self, older: bool, current: &str) -> String {
        let agent = &mut self.agent;
        let last = agent.history.len().checked_sub(1);
        let next = match (agent.recall, older) {
            (_, _) if last.is_none() => return current.to_string(),
            (None, false) => return current.to_string(),
            (None, true) => {
                agent.draft = current.to_string();
                last
            }
            (Some(i), true) => Some(i.saturating_sub(1)),
            (Some(i), false) if Some(i) < last => Some(i + 1),
            (Some(_), false) => None,
        };
        agent.recall = next;
        match next {
            Some(i) => agent.history[i].clone(),
            None => std::mem::take(&mut agent.draft),
        }
    }
    /// Sends `text` with the active pane's folder and selection. False keeps the text in the
    /// field (nothing was sent).
    pub(super) fn agent_send(&mut self, text: &str) -> bool {
        let text = text.trim();
        if text.is_empty() || !self.config.agent_enabled || self.agent.restoring_memory {
            return false;
        }
        if self.agent.reading_baseline {
            self.message("メモリの初回読み込みが終わってから送ってください");
            return false;
        }
        if self.agent.run.is_some() {
            self.message("エージェントの実行中です。終わるか中断してから送ってください");
            return false;
        }
        let p = self.active;
        let data = self.data(p);
        if data.dir.as_os_str().is_empty() {
            self.message("フォルダを開いてから依頼してください");
            return false;
        }
        let cwd = match shell::os_path(&data.dir) {
            Ok(dir) => dir,
            Err(e) => {
                self.fail(e);
                return false;
            }
        };
        // Nothing selected: the cursor item, as the context menu does.
        let cursor = self.panes[p].model.selection.borrow().count() == 0;
        let selection: Vec<PathBuf> =
            match self.targets(p).iter().map(|p| shell::os_path(p)).collect() {
                Ok(selection) => selection,
                Err(e) => {
                    self.fail(e);
                    return false;
                }
            };
        let passed = match (cursor, selection.first()) {
            (true, Some(item)) => format!(
                "カーソル: {}",
                listing::visible(
                    &item
                        .file_name()
                        .map_or_else(|| display(item), |n| n.to_string_lossy().into_owned())
                )
            ),
            (true, None) => "選択なし".to_string(),
            (false, _) => format!("選択{}件", selection.len()),
        };
        // The other shown panes, for "the other pane" in a request (writable when allowed).
        let mut panes: Vec<PathBuf> = Vec::new();
        for q in (0..self.visible()).filter(|&q| q != p) {
            let dir = self.data(q).dir.clone();
            if let Some(dir) = shell::os_path(&dir)
                .ok()
                .filter(|d| !d.as_os_str().is_empty() && *d != cwd)
                && !panes.contains(&dir)
            {
                panes.push(dir);
            }
        }
        let panes_writable =
            self.config.agent_panes && self.config.agent_access != agent::Access::Full;
        let others = if panes_writable && !panes.is_empty() {
            format!("  ·  ほかのペイン{}件にも書き込み可", panes.len())
        } else {
            String::new()
        };
        self.agent_push(1, format!("{}  ·  {passed}{others}", shown(&cwd)));
        self.agent_push(0, format!("› {text}"));
        if self.agent.history.last().is_none_or(|last| last != text) {
            self.agent.history.push(text.to_string());
            if self.agent.history.len() > AGENT_HISTORY {
                self.agent.history.remove(0);
            }
        }
        self.agent.recall = None;
        self.agent.draft.clear();
        let request = agent::Request {
            program: self.config.agent_path.clone(),
            cwd,
            selection,
            cursor,
            text: text.to_string(),
            access: self.config.agent_access,
            extra: self.config.agent_folders.clone(),
            panes,
            panes_writable,
            memory: self.config.agent_memory(),
            approved: self.config.agent_memory_approved.clone(),
            session: self.agent.session.clone(),
        };
        self.agent.id += 1;
        let id = self.agent.id;
        self.agent.run = Some(agent::start(request, move |event| {
            // One outstanding UI event: even a stream of small records must not
            // build an unbounded event-loop queue while the UI is busy.
            let (tx, rx) = mpsc::channel();
            slint::invoke_from_event_loop(move || {
                let accepted = CONTROLLER.with(|cell| {
                    let controller = cell.borrow().clone();
                    if let Some(c) = controller {
                        let mut c = c.borrow_mut();
                        // A cancelled first run must not establish a baseline for its successor.
                        if matches!(event, agent::Event::MemoryBaseline(_)) && id != c.agent.id {
                            return false;
                        }
                        c.handle(Reply::Agent(id, event));
                        true
                    } else {
                        false
                    }
                });
                let _ = tx.send(accepted);
            })
            .is_ok()
                && rx.recv().unwrap_or(false)
        }));
        self.agent.started = Instant::now();
        self.agent.status = "起動中…".into();
        self.agent
            .clock
            .start(slint::TimerMode::Repeated, Duration::from_secs(1), || {
                if let Some(c) = CONTROLLER.with(|c| c.borrow().clone())
                    && let Ok(c) = c.try_borrow()
                {
                    c.sync_agent();
                }
            });
        self.sync_agent();
        true
    }
    pub(super) fn agent_cancel(&mut self) {
        if let Some(run) = &self.agent.run {
            run.cancel();
            self.agent.status = "中断しています…".into();
            self.sync_agent();
        }
    }
    /// 新しい会話: forgets the conversation (stopping a run that goes on) and clears the log.
    pub(super) fn agent_new(&mut self) {
        if let Some(run) = self.agent.run.take() {
            run.cancel();
            self.agent.clock.stop();
            self.agent.id += 1;
        }
        self.agent.session = None;
        self.agent.lines.clear();
        self.agent.status = String::new();
        self.sync_agent();
    }
    /// コピー: the whole log as shown, one line per row.
    pub(super) fn agent_copy(&self) {
        let lines: Vec<String> = self
            .agent
            .lines
            .iter()
            .map(|line| line.text.to_string())
            .collect();
        if lines.is_empty() {
            self.message("コピーする会話がありません");
            return;
        }
        self.clipboard_text(&lines.join("\r\n"), "エージェントの会話をコピーしました");
    }
    pub(super) fn agent_version_received(
        &mut self,
        generation: u64,
        version: Result<String, String>,
    ) {
        if self.agent.accept_version(generation, version) {
            self.sync_agent();
        }
    }
    pub(super) fn agent_event(&mut self, id: u64, event: agent::Event) {
        // Memory belongs to the app even when 新しい会話 left this run behind.
        match event {
            agent::Event::MemoryBaseline(text) => self.accept_initial_memory(text),
            agent::Event::Memory(text) => self.memory_changed(text),
            _ if id != self.agent.id => {}
            agent::Event::Session(session) => self.agent.session = Some(session),
            agent::Event::Status(status) => {
                self.agent.status = status;
                self.sync_agent();
            }
            agent::Event::Log(kind, text) => self.agent_line(kind, text),
            agent::Event::Finished(outcome) => {
                self.agent.run = None;
                self.agent.clock.stop();
                let seconds = self.agent.started.elapsed().as_secs();
                match outcome {
                    agent::Outcome::Done => {
                        self.agent.status = format!("完了（{seconds}秒）");
                        self.message("エージェント: 完了しました");
                    }
                    agent::Outcome::Cancelled => {
                        self.agent_push(4, "中断しました".into());
                        self.agent.status = "中断しました".into();
                        self.message("エージェント: 中断しました");
                    }
                    agent::Outcome::MemoryPending => {
                        self.agent_push(4, "メモリの変更を確認してから送り直してください（↑ で依頼を呼び出せます）".into());
                        self.agent.status = "メモリの確認待ち".into();
                    }
                    agent::Outcome::Failed(error) => {
                        let first = error.lines().next().unwrap_or_default().to_string();
                        let lower = error.to_lowercase();
                        self.agent_push(3, error);
                        if ["login", "log in", "sign in", "unauthorized", "401", "auth"]
                            .iter()
                            .any(|w| lower.contains(w))
                        {
                            self.agent_push(4, "サインインが必要かもしれません。ターミナルで codex login を実行してください".into());
                        }
                        self.agent.status = "エラー".into();
                        self.fail(format!("エージェント: {first}"));
                    }
                }
                self.sync_agent();
                // Folders the watch does not cover (other panes' parents, moved-to places)
                // show the agent's changes too.
                self.refresh_shown(None);
            }
        }
    }
    pub(super) fn accept_initial_memory(&mut self, text: String) {
        if self.config.agent_memory_approved.is_none() {
            self.config.agent_memory_approved = Some(text);
            if let Err(e) = self.save_config() {
                self.fail(format!("設定を保存できません: {e}"));
            }
        }
    }
    /// The memory file no longer holds the accepted text: show what changed.
    fn memory_changed(&mut self, text: String) {
        if self.agent.restoring_memory {
            return;
        }
        let Some(ui) = self.ui.upgrade() else { return };
        let approved = self
            .config
            .agent_memory_approved
            .clone()
            .unwrap_or_default();
        let diff = agent::memory_diff(&approved, &text);
        if diff.is_empty() {
            if self.agent.memory.take().is_some() {
                self.close_memory_dialog();
            }
            // Only line ends: nothing anyone could be told to do.
            self.config.agent_memory_approved = Some(text);
            if let Err(e) = self.save_config() {
                self.fail(format!("設定を保存できません: {e}"));
            }
            return;
        }
        let lines: Vec<AgentLine> = diff
            .into_iter()
            .map(|(kind, text)| {
                let text = match kind {
                    1 => format!("+ {text}"),
                    2 => format!("- {text}"),
                    3 => "⋯".to_string(),
                    _ => format!("  {text}"),
                };
                AgentLine {
                    kind,
                    text: text.into(),
                }
            })
            .collect();
        self.agent.memory = Some(text);
        ui.set_memory_error("".into());
        ui.set_memory_file(pathinput::display(&self.config.agent_memory()).into());
        ui.set_memory_lines(ModelRc::from(Rc::new(slint::VecModel::from(lines))));
        ui.set_memory_open(true);
        ui.invoke_focus_memory();
        self.apply_opacity();
    }
    /// 0 採用, 1 元に戻す, 2 あとで (the next request asks again).
    pub(super) fn memory_answer(&mut self, code: i32) {
        if self.agent.restoring_memory {
            return;
        }
        if code == 1 {
            let Some(reviewed) = self.agent.memory.clone() else {
                return;
            };
            let file = self.config.agent_memory();
            let approved = self
                .config
                .agent_memory_approved
                .clone()
                .unwrap_or_default();
            self.agent.restoring_memory = true;
            if let Some(ui) = self.ui.upgrade() {
                ui.set_memory_error("".into());
                ui.set_memory_restoring(true);
            }
            std::thread::spawn(move || {
                post(Reply::MemoryRestored(agent::restore_memory(
                    &file, &reviewed, &approved,
                )));
            });
            return;
        }
        let Some(text) = self.agent.memory.take() else {
            return;
        };
        match code {
            0 => {
                self.config.agent_memory_approved = Some(text);
                match self.save_config() {
                    Ok(()) => self.message("メモリの変更を採用しました"),
                    Err(e) => self.fail(format!("設定を保存できません: {e}")),
                }
            }
            _ => self.message("メモリの変更は保留中です。次の依頼の前にもう一度確認します"),
        }
        self.close_memory_dialog();
    }

    pub(super) fn memory_restored(&mut self, result: std::io::Result<agent::MemoryRestore>) {
        self.agent.restoring_memory = false;
        if let Some(ui) = self.ui.upgrade() {
            ui.set_memory_restoring(false);
        }
        match result {
            Ok(agent::MemoryRestore::Restored) => {
                self.agent.memory = None;
                self.close_memory_dialog();
                self.message("メモリを元に戻しました");
            }
            Ok(agent::MemoryRestore::Changed(text)) => {
                self.message("メモリの内容が変わりました");
                self.memory_changed(text);
            }
            Err(e) => {
                let message = format!("メモリを元に戻せません: {e}");
                if let Some(ui) = self.ui.upgrade() {
                    ui.set_memory_error(message.clone().into());
                }
                self.fail(message);
            }
        }
    }

    fn close_memory_dialog(&self) {
        if let Some(ui) = self.ui.upgrade() {
            ui.set_memory_open(false);
            if ui.get_agent_open() {
                ui.invoke_focus_agent();
            } else {
                ui.invoke_focus_pane(self.active as i32);
            }
        }
        self.apply_opacity();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_current_cli_generation_can_update_the_version() {
        let mut agent = Agent::new();
        let first_a = agent.request_version(true).unwrap();
        agent.invalidate_version(); // A -> B
        let b = agent.request_version(true).unwrap();
        agent.invalidate_version(); // B -> A

        assert!(!agent.accept_version(first_a, Ok("old A".into())));
        assert!(!agent.accept_version(b, Err("old B".into())));
        assert!(agent.version.is_none());
        assert_eq!(agent.request_version(false), None);
        let current_a = agent.request_version(true).unwrap();
        assert!(agent.accept_version(current_a, Ok("current A".into())));
        assert!(!agent.accept_version(b, Ok("old B".into())));
        assert!(!agent.accept_version(first_a, Ok("old A".into())));
        assert_eq!(agent.version, Some(Ok("current A".into())));
        assert_eq!(agent.request_version(true), None);
    }
}
