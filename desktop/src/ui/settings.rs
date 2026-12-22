//! 非系统选项直接写入已验证的当前值；系统开关单独暂存，避免切换标签时误提交。
use super::*;
use anyhow::{Context as _, Result};

pub(super) const SYSTEM: usize = 4;
pub(super) const ABOUT: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SystemDraft {
    pub resume_on_launch: bool,
    pub clipboard: bool,
    pub hide_idle: bool,
    pub snap_edges: bool,
}

impl From<Behavior> for SystemDraft {
    fn from(b: Behavior) -> Self {
        Self {
            resume_on_launch: b.resume_on_launch,
            clipboard: b.clipboard,
            hide_idle: b.hide_idle,
            snap_edges: b.snap_edges,
        }
    }
}

impl SystemDraft {
    fn apply(self, b: &mut Behavior) {
        b.resume_on_launch = self.resume_on_launch;
        b.clipboard = self.clipboard;
        b.hide_idle = self.hide_idle;
        b.snap_edges = self.snap_edges;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InputKind {
    Speed,
    Global,
    Proxy,
    UserAgent,
}

impl InputKind {
    pub(super) fn is_limit(self) -> bool {
        matches!(self, Self::Speed | Self::Global)
    }
}

fn limit_error(message: &str, effective: u64) -> String {
    let current = if effective == 0 {
        tr("不限速", "Unlimited").to_owned()
    } else {
        format!("{effective} KiB/s")
    };
    local_format!("{message} · 当前 {current}", "{message} · Using {current}")
}

pub(super) fn parse_limit(s: &str) -> Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(0);
    }
    s.parse::<u64>()
        .ok()
        .filter(|v| v.checked_mul(1024).is_some())
        .context(tr(
            "限速请填写有效的非负整数",
            "Enter a valid whole number of 0 or more",
        ))
}

impl Desktop {
    fn system_dirty(&self) -> bool {
        #[cfg(windows)]
        if matches!(self.login,Ok((old,new)) if old!=new) {
            return true;
        }
        self.system != self.queue.preferences.behavior.into()
    }
    pub(super) fn saving_system(&self) -> bool {
        self.settings_index == SYSTEM && self.system_dirty()
    }

    pub(super) fn settings_header(
        &self,
    ) -> (&'static str, &'static str, &'static str, &'static str) {
        let note = match self.settings_index {
            ABOUT => tr(
                "许可原文可离线查看。",
                "License texts are available offline.",
            ),
            SYSTEM if self.system_dirty() => tr(
                "保存后生效。取消将放弃系统更改。",
                "Save to apply system changes.",
            ),
            SYSTEM => tr(
                "手动暂停的任务保持暂停。",
                "Manually paused tasks stay paused.",
            ),
            2 => tr(
                "网络设置用于下次开始或继续的下载。",
                "New connections use the updated settings.",
            ),
            1 => match self.behavior.after_download {
                AfterDownload::Nothing => tr(
                    "下载通知可在桌面中单独设置。",
                    "Choose notifications in Desktop.",
                ),
                AfterDownload::OpenFolder => tr(
                    "批量下载时，同一文件夹只打开一次。",
                    "Each folder opens once per batch.",
                ),
                AfterDownload::Quit => tr(
                    "全部任务完成后退出，编辑时保持打开。",
                    "Quit when all tasks finish. Keep open while editing.",
                ),
            },
            3 => tr(
                "右键可关闭悬浮窗，下载不受影响。",
                "Right-click the floating window to hide it.",
            ),
            _ if self.ramp => tr(
                "新任务在连接上限内自动调节。",
                "New downloads adapt within the limit.",
            ),
            _ => tr("下载参数仅用于新任务。", "Applies to new downloads."),
        };
        let action = if self.saving_system() {
            tr("保存设置", "Save")
        } else {
            tr("返回首页", "Home")
        };
        (tr("下载设置", "Settings"), action, "settings", note)
    }

    pub(super) fn finish_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_limit(window, cx);
        if !self.saving_system() {
            if self.system_dirty() {
                // 保留在其他页签时尚未处理的系统草稿，把用户带回保存或取消的位置。
                self.settings_index = SYSTEM;
                self.error = None;
                self.focus.focus(window, cx);
                cx.notify();
            } else {
                self.cancel(window, cx);
            }
            return;
        }
        match self.save_system() {
            Ok(()) => {
                self.sync_windows(cx);
                self.cancel(window, cx);
                self.confirm(tr("系统设置已保存", "System settings saved"), cx);
            }
            Err(e) => {
                self.error = Some(e.to_string());
                cx.notify();
            }
        }
    }

    fn save_system(&mut self) -> Result<()> {
        let mut prefs = self.queue.preferences.clone();
        self.system.apply(&mut prefs.behavior);
        #[cfg(windows)]
        let login = self.login.as_ref().ok().copied().filter(|(a, b)| a != b);
        #[cfg(windows)]
        if let Some((_, enable)) = login {
            crate::startup::set_enabled(enable)?;
        }
        if let Err(error) = self.persist(self.queue.folder.clone(), self.queue.defaults, prefs) {
            #[cfg(windows)]
            if let Some((old, _)) = login {
                crate::startup::set_enabled(old)?;
            }
            return Err(error);
        }
        #[cfg(windows)]
        if let Some((_, new)) = login {
            self.login = Ok((new, new));
        }
        self.behavior = self.queue.preferences.behavior;
        Ok(())
    }

    fn persist(&mut self, path: PathBuf, options: Defaults, prefs: Preferences) -> Result<()> {
        if let Err(error) = self.queue.set_defaults(path, options, prefs) {
            self.folder = self.queue.folder.clone();
            self.connections = self.queue.defaults.connections;
            self.ramp = self.queue.defaults.ramp;
            self.folders = self.queue.preferences.folders;
            self.behavior = self.queue.preferences.behavior;
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn apply_folder(&mut self, cx: &mut Context<Self>) {
        self.error = self
            .persist(
                self.folder.clone(),
                self.queue.defaults,
                self.queue.preferences.clone(),
            )
            .err()
            .map(|e| e.to_string());
        cx.notify();
    }

    pub(super) fn apply_choice(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Page::Adjust(id) = self.page {
            let result = self.adjust_transfer(id, None);
            self.error = result.err().map(|e| e.to_string());
            return;
        }
        if self.page != Page::Defaults || self.settings_index == SYSTEM {
            return;
        }
        if self.settings_index == 2 {
            if self.proxy_mode == ProxyMode::Custom && self.proxy.read(cx).value().trim().is_empty()
            {
                // 地址填全以前沿用原有连接方式。
                self.error = None;
                return;
            }
            self.apply_input(InputKind::Proxy, cx);
            return;
        }
        let old = self.queue.preferences.behavior;
        let mut prefs = self.queue.preferences.clone();
        prefs.behavior = self.behavior;
        prefs.folders = self.folders;
        let defaults = Defaults {
            connections: self.connections,
            ramp: self.ramp,
            ..self.queue.defaults
        };
        if let Err(error) = self.persist(self.folder.clone(), defaults, prefs) {
            self.error = Some(error.to_string());
            return;
        }
        self.error = None;
        if old.theme != self.behavior.theme {
            platform::set_theme(self.behavior.theme, cx);
        }
        if old.english != self.behavior.english {
            super::set_language(self.behavior.english);
            self.localize(w, cx);
            self.tray
                .tooltip(tr("BoltFlow · 打开下载管理器", "BoltFlow · Open downloads").to_owned());
            if let Some(handle) = self.monitor {
                let _ = handle.update(cx, |_, window, _| {
                    window.set_window_title(tr("BoltFlow · 悬浮窗", "BoltFlow · Monitor"))
                });
            }
            cx.refresh_windows();
        }
        if old.background != self.behavior.background || old.floating != self.behavior.floating {
            self.sync_windows(cx);
        }
    }

    fn adjust_transfer(&mut self, id: usize, limit: Option<u64>) -> Result<()> {
        let row = self
            .queue
            .find(id)
            .context(tr("找不到此任务", "Download not found"))?;
        let limit = limit.unwrap_or(row.file.limit);
        if (row.file.connections, row.file.limit) == (self.connections, limit) {
            return Ok(());
        }
        let previous = row.file.connections;
        self.queue
            .adjust(id, self.connections, limit)
            .inspect_err(|_| self.connections = previous)
    }

    // 新建表单的限速只随任务提交；只有当前显示的即时设置能写回队列。
    fn live_limit(&self) -> Option<(InputKind, u64)> {
        match self.page {
            Page::Adjust(id) => Some((InputKind::Speed, self.queue.find(id)?.file.limit)),
            Page::Defaults if self.settings_index == 0 => {
                Some((InputKind::Speed, self.queue.defaults.limit))
            }
            Page::Defaults if self.settings_index == 1 => Some((
                InputKind::Global,
                self.queue.preferences.behavior.global_kib,
            )),
            _ => None,
        }
    }

    pub(super) fn edit_limit(&mut self, kind: InputKind, cx: &mut Context<Self>) {
        if !self.live_limit().is_some_and(|(shown, _)| shown == kind) {
            return;
        }
        self.error = None;
        // 替换 GPUI Task 会取消上一次等待。到期读取完整文本，而非捕获逐键的数字。
        self.limit_timer = Some(cx.spawn(async move |view, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            let _ = view.update(cx, |this, cx| this.apply_input(kind, cx));
        }));
        cx.notify();
    }

    pub(super) fn flush_limit(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some((kind, _)) = self.live_limit() else {
            return;
        };
        if self.limit_timer.is_some() {
            self.apply_input(kind, cx);
        }
        // 校验或写盘失败后，失焦时回显引擎正在使用的值，避免无效草稿跨页残留。
        if let Some((_, current)) = self.live_limit() {
            let field = if kind == InputKind::Global {
                &self.global_limit
            } else {
                &self.speed
            };
            if parse_limit(&field.read(cx).value()).ok() != Some(current) {
                let text = if current == 0 {
                    String::new()
                } else {
                    current.to_string()
                };
                field.update(cx, |input, cx| input.set_value(text, w, cx));
            }
        }
    }

    pub(super) fn apply_input(&mut self, kind: InputKind, cx: &mut Context<Self>) {
        let current = self.live_limit().filter(|(shown, _)| *shown == kind);
        if kind.is_limit() {
            if current.is_none() {
                return;
            }
            self.limit_timer = None;
        } else if self.page != Page::Defaults || self.settings_index != 2 {
            return;
        }
        let result = (|| -> Result<()> {
            let mut prefs = self.queue.preferences.clone();
            let mut defaults = self.queue.defaults;
            match kind {
                InputKind::Speed => {
                    let limit = parse_limit(&self.speed.read(cx).value())?;
                    if let Page::Adjust(id) = self.page {
                        return self.adjust_transfer(id, Some(limit));
                    }
                    defaults.limit = limit;
                }
                InputKind::Global => {
                    prefs.behavior.global_kib = parse_limit(&self.global_limit.read(cx).value())?
                }
                InputKind::Proxy => {
                    prefs.network.proxy = self.proxy_mode.address(&self.proxy.read(cx).value())?
                }
                InputKind::UserAgent => {
                    prefs.network.user_agent = self.user_agent.read(cx).value().trim().to_owned()
                }
            }
            self.persist(self.queue.folder.clone(), defaults, prefs)?;
            self.behavior.global_kib = self.queue.preferences.behavior.global_kib;
            Ok(())
        })();
        self.error = result.err().map(|e| match current {
            Some((_, value)) => limit_error(&e.to_string(), value),
            None => e.to_string(),
        });
        cx.notify();
    }
}
