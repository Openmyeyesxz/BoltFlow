//! 新建任务与传输设置共用字段。保存目录由系统文件夹选择器提供。
use super::*;
use anyhow::{Context as _, Result, ensure};

// 先检查剪贴板原文，单行输入控件和 URL 解析器都可能折叠换行。
pub(super) fn multiple_links(text: &str) -> bool {
    text.trim().contains(['\r', '\n'])
}

fn single_link_hint() -> &'static str {
    tr("请只粘贴一条下载链接", "Paste one download URL at a time")
}

pub(super) fn parse_url(raw: &str) -> Result<Url> {
    ensure!(!multiple_links(raw), single_link_hint());
    let mut url = Url::parse(raw.trim())
        .context(tr("请粘贴完整的下载链接", "Paste the full download URL"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host().is_some(),
        tr(
            "只支持 HTTP 或 HTTPS 链接",
            "Only HTTP and HTTPS links are supported"
        )
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        tr(
            "请使用不含账号密码的链接",
            "Use a URL without embedded credentials"
        )
    );
    url.set_fragment(None);
    Ok(url)
}

pub(super) fn output_name(url: &Url, filename: &str) -> Result<String> {
    let mut name = if filename.trim().is_empty() {
        suggested_name(url)
    } else {
        filename.trim().to_owned()
    };
    ensure!(
        name != "."
            && name != ".."
            && !name.ends_with('.')
            && !name
                .chars()
                .any(|c| c.is_control() || "\\/:*?\"<>|".contains(c)),
        tr(
            "文件名含有无效字符，请重新填写",
            "The file name contains invalid characters"
        )
    );
    if boltflow::is_hls(url) && !name.to_ascii_lowercase().ends_with(".ts") {
        if name.to_ascii_lowercase().ends_with(".m3u8") {
            name.truncate(name.len() - 5);
        }
        name.push_str(".ts");
    }
    Ok(name)
}

fn field(label: &'static str, content: impl IntoElement) -> Div {
    h_flex()
        .w_full()
        .gap(px(14.))
        .child(
            div()
                .w(px(86.))
                .flex_shrink_0()
                .text_color(tone(SUB))
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(content))
}

impl Desktop {
    pub(super) fn paste_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        if multiple_links(&text) {
            self.paste_batch(text, window, cx);
            return;
        }
        self.open_form(None, window, cx);
        let raw = text.trim();
        if parse_url(raw).is_ok() {
            self.url
                .update(cx, |s, cx| s.set_value(raw.to_owned(), window, cx));
        } else {
            self.error = Some(
                tr(
                    "剪贴板中没有可用的 HTTP 或 HTTPS 链接",
                    "No HTTP or HTTPS link on the clipboard",
                )
                .into(),
            );
        }
        cx.notify();
    }

    fn single_url_input(&self, cx: &Context<Self>) -> Input {
        let owner = cx.weak_entity();
        Input::new(&self.url)
            .cleanable(true)
            .prefix(icon("link", 16.))
            .on_paste(move |item, _, cx| {
                if !item.text().is_some_and(|text| multiple_links(&text)) {
                    return false;
                }
                let _ = owner.update(cx, |this, cx| {
                    this.error = Some(single_link_hint().into());
                    cx.notify();
                });
                true
            })
    }

    pub(super) fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_limit(window, cx);
        if self.page == Page::Batch && self.restore_single(window, cx) {
            return;
        }
        if self.page == Page::New {
            self.reset_inspection(window, cx);
        }
        if self.page == Page::Defaults {
            self.behavior = self.queue.preferences.behavior;
            self.system = self.behavior.into();
        }
        if self.return_to == Page::Home {
            self.go_home(window, cx);
            return;
        }
        self.page = self.return_to;
        self.error = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn open_form(
        &mut self,
        id: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.return_to = self.page;
        self.error = None;
        self.advanced = id.is_some();
        let limit = if let Some(id) = id {
            let Some(row) = self.queue.find(id) else {
                return;
            };
            self.page = Page::Adjust(id);
            self.connections = row.file.connections;
            row.file.limit
        } else {
            self.page = Page::New;
            self.reset_inspection(window, cx);
            self.set_times(Schedule::default(), window, cx);
            self.folder = self.queue.folder.clone();
            self.name.update(cx, |s, cx| s.set_value("", window, cx));
            let draft = if self.return_to == Page::Home {
                self.link.read(cx).value().to_string()
            } else {
                String::new()
            };
            self.url.update(cx, |s, cx| s.set_value(draft, window, cx));
            self.ramp = self.queue.defaults.ramp;
            self.connections = self.queue.defaults.connections;
            self.queue.defaults.limit
        };
        self.speed.update(cx, |s, cx| {
            s.set_value(
                if limit == 0 {
                    String::new()
                } else {
                    limit.to_string()
                },
                window,
                cx,
            )
        });
        let input = if id.is_some() { &self.speed } else { &self.url };
        input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub(super) fn open_defaults(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.return_to = Page::Home;
        self.page = Page::Defaults;
        self.error = None;
        self.folder = self.queue.folder.clone();
        self.connections = self.queue.defaults.connections;
        self.ramp = self.queue.defaults.ramp;
        self.settings_index = 0;
        self.behavior = self.queue.preferences.behavior;
        self.system = self.behavior.into();
        #[cfg(windows)]
        {
            self.login = crate::startup::enabled()
                .map(|value| (value, value))
                .map_err(|e| e.to_string());
        }
        let cap = self.behavior.global_kib;
        self.global_limit.update(cx, |s, cx| {
            s.set_value(
                if cap == 0 {
                    String::new()
                } else {
                    cap.to_string()
                },
                window,
                cx,
            )
        });
        self.folders = self.queue.preferences.folders;
        let network = &self.queue.preferences.network;
        self.proxy_mode = ProxyMode::from_saved(&network.proxy);
        self.user_agent.update(cx, |s, cx| {
            s.set_value(network.user_agent.clone(), window, cx)
        });
        let address = if self.proxy_mode == ProxyMode::Custom {
            network.proxy.clone()
        } else {
            String::new()
        };
        self.proxy
            .update(cx, |s, cx| s.set_value(address, window, cx));
        let limit = self.queue.defaults.limit;
        self.speed.update(cx, |input, cx| {
            input.set_value(
                if limit == 0 {
                    String::new()
                } else {
                    limit.to_string()
                },
                window,
                cx,
            );
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        cx.notify();
    }

    pub(super) fn open_renew(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.return_to = Page::List;
        self.page = Page::Renew(id);
        self.error = None;
        self.url.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn make_file(
        &self,
        raw: &str,
        filename: &str,
        folder: PathBuf,
        options: Defaults,
        schedule: Schedule,
    ) -> Result<FileTask> {
        let url = parse_url(raw)?;
        let name = output_name(&url, filename)?;
        let path = crate::files::destination(&folder, &name, self.queue.preferences.folders);
        Ok(FileTask {
            schedule,
            url: url.to_string(),
            path,
            state: State::Waiting,
            connections: options.connections,
            limit: options.limit,
            ramp: options.ramp,
            saved: 0,
            total: 0,
            segments: (0, 0),
            may_restart: false,
            error: String::new(),
            issue: None,
            pending_url: None,
            log: Default::default(),
        })
    }

    pub(super) fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_as(false, window, cx);
    }
    pub(super) fn submit_copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.submit_as(true, window, cx);
    }
    fn submit_as(&mut self, copy: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.page == Page::Defaults {
            self.finish_settings(window, cx);
            return;
        }
        if matches!(self.page, Page::Adjust(_)) {
            self.cancel(window, cx);
            return;
        }
        let raw = self.speed.read(cx).value();
        let origin = self.page;
        let outcome = (|| -> Result<()> {
            if self.page == Page::Batch {
                self.submit_batch(cx)?;
                self.search.update(cx, |s, cx| s.set_value("", window, cx));
                return Ok(());
            }
            if let Page::Plan(id) = self.page {
                let schedule = self.times(cx)?;
                return self.queue.set_schedule(id, schedule);
            }
            if let Page::Renew(id) = self.page {
                let url = parse_url(&self.url.read(cx).value())?;
                self.queue.renew(id, url)?;
                self.tab = Tab::All;
                return Ok(());
            }
            if matches!(self.page, Page::Log(_)) {
                return Ok(());
            }
            if let Page::Forget { id, delete_file } = self.page {
                self.ensure_removal_ready()?;
                if delete_file {
                    self.queue.remove_selected([id], &[id].into())?;
                } else {
                    self.queue.remove_records([id])?;
                }
                self.selected = None;
                return Ok(());
            }
            let limit = super::settings::parse_limit(&raw).inspect_err(|_| self.advanced = true)?;
            let options = Defaults {
                connections: self.connections,
                limit,
                ramp: self.ramp,
            };
            boltflow::Controls::new(self.connections, limit)
                .inspect_err(|_| self.advanced = true)?;
            match self.page {
                Page::New => {
                    let url = self.url.read(cx).value();
                    let name = self.name.read(cx).value();
                    ensure!(
                        self.inspection.pending.is_none(),
                        tr("正在检查链接，请稍候。", "Checking the link. Please wait.")
                    );
                    let chosen = if name.trim().is_empty() {
                        self.inspected_name(&url).unwrap_or("")
                    } else {
                        name.trim()
                    };
                    let task = self.make_file(
                        &url,
                        chosen,
                        self.folder.clone(),
                        options,
                        self.times(cx)?,
                    )?;
                    let Some(id) = self.add_checked(task, copy, window, cx)? else {
                        return Ok(());
                    };
                    self.inspection.conflict = None;
                    if self.return_to == Page::Home
                        && self.link.read(cx).value().trim() == url.trim()
                    {
                        self.link.update(cx, |s, cx| s.set_value("", window, cx));
                    }
                    self.tab = Tab::All;
                    self.search.update(cx, |s, cx| s.set_value("", window, cx));
                    self.category = None;
                    self.filter_open = false;
                    self.selected = Some(id);
                }
                _ => {}
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => {
                if origin == Page::New && self.inspection.conflict.is_some() {
                    return;
                }
                self.cancel(window, cx);
                if matches!(origin, Page::Forget { .. }) {
                    self.confirm_removal(1, cx);
                }
            }
            Err(e) => {
                self.error = Some(e.to_string());
                cx.notify();
            }
        }
    }

    fn choose_folder(&self, cx: &mut Context<Self>) {
        let choice = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr("选择下载目录", "Choose download folder").into()),
        });
        cx.spawn(async move |view, cx| {
            let result = choice.await;
            let _ = view.update(cx, |this, cx| {
                if !matches!(this.page, Page::New | Page::Defaults | Page::Batch) {
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(dir) = paths.into_iter().next() {
                            this.folder = dir;
                            if this.page == Page::Defaults {
                                this.apply_folder(cx);
                            }
                        }
                    }
                    Ok(Err(e)) => this.error = Some(e.to_string()),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn folder_control(&self, cx: &mut Context<Self>) -> Div {
        let full = self.folder.to_string_lossy().to_string();
        h_flex()
            .flex_1()
            .min_w_0()
            .justify_end()
            .gap(px(10.))
            .child(
                div()
                    .id("directory-path")
                    .min_w_0()
                    .text_ellipsis()
                    .child(full.clone())
                    .text_size(px(13.))
                    .text_color(tone(SUB))
                    .tooltip(move |w, cx| {
                        component::tooltip::Tooltip::new(full.clone()).build(w, cx)
                    }),
            )
            .child(
                Button::new("browse")
                    .small()
                    .icon(icon("folder-open", 15.))
                    .label(tr("更改", "Change"))
                    .on_click(cx.listener(|this, _, _, cx| this.choose_folder(cx))),
            )
    }

    fn new_task_body(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let compact = window.viewport_size().height < px(695.);
        let angle = motion::transition(
            "advanced-angle",
            if self.advanced { 1.0_f32 } else { 0.0 },
            transition(160),
            window,
            cx,
        );
        let mut fields = v_flex()
            .py(px(if compact { 6. } else { 18. }))
            .gap(px(if compact { 8. } else { 16. }))
            .child(field(
                tr("下载链接", "URL"),
                h_flex()
                    .w_full()
                    .gap(px(6.))
                    .child(div().min_w_0().flex_1().child(self.single_url_input(cx)))
                    .child(self.inspect_button(cx)),
            ))
            .child(field(
                tr("文件名", "File name"),
                Input::new(&self.name).cleanable(true),
            ))
            .child(field(tr("保存到", "Save to"), self.folder_control(cx)));
        fields = self.preview_fields(fields, cx);
        let limit = self.speed.read(cx).value();
        let info = if matches!(limit.trim(), "" | "0") {
            tr("不限速", "Unlimited").into()
        } else {
            format!("{} KiB/s", limit.trim())
        };
        let section = h_flex()
            .justify_between()
            .border_t_1()
            .border_color(tone(LINE))
            .pt(px(if compact { 5. } else { 12. }))
            .child(
                Button::new("options")
                    .small()
                    .ghost()
                    .icon(
                        icon("chevron-right", 16.)
                            .rotate(radians(angle * std::f32::consts::FRAC_PI_2)),
                    )
                    .toggled(self.advanced)
                    .label(tr("传输设置", "Transfer"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.advanced = !this.advanced;
                        cx.notify();
                    })),
            )
            .when(!self.advanced, |s| {
                s.child(
                    div()
                        .text_color(tone(SUB))
                        .text_size(px(12.))
                        .child(local_format!(
                            "最多 {} 路  ·  {info}",
                            "Up to {} connections  ·  {info}",
                            self.connections
                        )),
                )
            });
        fields = fields.child(self.time_fields(false)).child(section);
        if angle > 0. {
            fields = fields.child(MotionReveal::new(
                "expanded-options",
                angle,
                self.transfer_fields(window, cx)
                    .opacity(angle)
                    .into_any_element(),
            ));
        }
        fields
    }

    fn log_content(&self, id: usize) -> Div {
        let Some(row) = self.queue.find(id) else {
            return div();
        };
        let events = row.file.log.entries();
        v_flex()
            .gap(px(12.))
            .py(px(16.))
            .child(
                div()
                    .text_ellipsis()
                    .font_weight(FontWeight::MEDIUM)
                    .child(row.file.name()),
            )
            .child(
                v_flex()
                    .id("task-log")
                    .max_h(px(268.))
                    .overflow_y_scroll()
                    .when(events.is_empty(), |el| {
                        el.child(tr("暂无记录", "No events yet"))
                    })
                    .children(events.iter().rev().enumerate().map(|(i, entry)| {
                        let (time, event) =
                            entry.split_once("    ").unwrap_or(("", entry.as_str()));
                        h_flex()
                            .gap(px(12.))
                            .py(px(10.))
                            .border_b_1()
                            .border_color(tone(LINE))
                            .child(div().size(px(6.)).rounded_full().bg(tone(if i == 0 {
                                BLUE
                            } else {
                                0xb4c2d3
                            })))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(tone(SUB))
                                    .w(px(141.))
                                    .child(time.to_string()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(13.))
                                    .child(event.to_string()),
                            )
                    })),
            )
    }

    pub(super) fn form(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, action, glyph, footnote) = match self.page {
            Page::Defaults => self.settings_header(),
            Page::Batch => (
                tr("批量下载", "Batch download"),
                tr("加入队列", "Add to queue"),
                "list-plus",
                tr(
                    "重复链接自动跳过，同名文件另存",
                    "Duplicate links are skipped. File names stay unique.",
                ),
            ),
            Page::Plan(_) => (
                tr("定时下载", "Schedule"),
                tr("保存计划", "Save schedule"),
                "clock-3",
                tr("设定一次开始或暂停时间", "Set a one-time start or pause."),
            ),
            Page::New => (
                tr("新建下载", "New download"),
                tr("开始下载", "Download"),
                "file-down",
                tr(
                    "支持 HTTP、HTTPS 和 M3U8 点播",
                    "HTTP, HTTPS and M3U8 on demand",
                ),
            ),
            Page::Adjust(_) => (
                tr("传输设置", "Transfer"),
                tr("返回列表", "Back to list"),
                "sliders-horizontal",
                tr("仅更改当前任务", "Applies to this download only."),
            ),
            Page::Renew(_) => (
                tr("更新下载链接", "Update download URL"),
                tr("核对并继续", "Verify and resume"),
                "link",
                tr(
                    "核对已保存的分块可能产生额外流量",
                    "Verification may use extra data.",
                ),
            ),
            Page::Log(_) => (
                tr("任务日志", "Activity log"),
                tr("返回列表", "Back to list"),
                "logs",
                tr("最近 30 条事件 · UTC", "Last 30 events · UTC"),
            ),
            Page::Forget { id, delete_file } => (
                if self
                    .queue
                    .find(id)
                    .is_some_and(|row| row.file.state == State::Complete)
                {
                    tr("移除记录", "Remove from history")
                } else {
                    tr("移除任务", "Remove download")
                },
                Self::removal_action(delete_file),
                "trash",
                tr(
                    "8 秒内可撤销。退出或再次移除会提前结束撤销期。",
                    "Undo for 8s, until exit or the next removal.",
                ),
            ),
            _ => unreachable!(),
        };
        let compact =
            window.viewport_size().height < px(if self.page == Page::New { 695. } else { 590. });
        let mut heading = h_flex()
            .px(px(26.))
            .h(px(if compact { 54. } else { 68. }))
            .w_full()
            .gap(px(11.))
            .border_b_1()
            .border_color(tone(LINE))
            .child(
                icon(glyph, 20.).text_color(tone(if matches!(self.page, Page::Forget { .. }) {
                    RED
                } else {
                    BLUE
                })),
            )
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(18.))
                    .child(title),
            )
            .child(div().flex_1());
        if self.page == Page::Defaults {
            heading = heading.child(self.settings_tabs(window, cx));
        }
        if self.page == Page::New {
            heading = heading.child(
                Button::new("batch-new")
                    .small()
                    .ghost()
                    .icon(icon("list-plus", 15.))
                    .label(tr("批量下载", "Batch download"))
                    .on_click(cx.listener(|this, _, w, cx| this.open_batch(w, cx))),
            );
        }
        let content = match self.page {
            Page::Defaults => self.defaults_body(window, cx),
            Page::Batch => self.batch_body(cx),
            Page::Plan(id) => {
                let row = self.queue.find(id);
                v_flex()
                    .py(px(18.))
                    .gap(px(16.))
                    .child(
                        div()
                            .text_ellipsis()
                            .child(row.map(|r| r.file.name()).unwrap_or_default()),
                    )
                    .child(self.time_fields(row.is_some_and(|r| r.file.state.active())))
            }
            Page::New => self.new_task_body(window, cx),
            Page::Log(id) => self.log_content(id),
            Page::Adjust(id) | Page::Renew(id) | Page::Forget { id, .. } => {
                let name = self
                    .queue
                    .find(id)
                    .map(|row| row.file.name())
                    .unwrap_or_default();
                let mut actions = v_flex().py(px(18.)).gap(px(12.)).child(
                    div()
                        .text_ellipsis()
                        .font_weight(FontWeight::MEDIUM)
                        .child(name),
                );
                if let Page::Renew(_) = self.page {
                    actions = actions
                        .child(self.single_url_input(cx))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(tone(SUB))
                                .child(tr("粘贴同一文件的新直链。内容不匹配时会保留原断点。", "Paste a new URL for the same file. If the content differs, saved progress is kept.")),
                        );
                } else if let Page::Forget { delete_file, .. } = self.page {
                    if let Some(row) = self
                        .queue
                        .find(id)
                        .filter(|r| r.file.state == State::Complete)
                    {
                        let path = row.file.path.to_string_lossy().into_owned();
                        actions = actions.child(
                            div().id("remove-local-path").text_color(tone(SUB)).text_size(px(12.))
                                .text_ellipsis().child(path.clone())
                                .tooltip(move |w,cx| component::tooltip::Tooltip::new(path.clone()).build(w,cx))
                        ).child(self.local_file_choice(delete_file, cx))
                        .child(div().text_size(px(13.))
                            .text_color(tone(if delete_file { RED } else { SUB }))
                            .child(if delete_file {
                                tr("撤销期结束后将永久删除此文件。", "This file will be permanently deleted when undo expires.")
                            } else {
                                tr("仅移除下载记录，文件将保留在原位置。", "Only the history entry will be removed. The file stays on disk.")
                            }));
                    } else {
                        actions = actions.child(div().text_color(tone(SUB)).child(tr(
                            "移除任务并清理临时文件和断点？下次下载将从头开始。",
                            "Remove this download and its temporary files? A new download will start from the beginning.",
                        )));
                    }
                } else {
                    actions = actions.child(self.transfer_fields(window, cx));
                }
                actions
            }
            _ => div(),
        };
        let immediate = matches!(self.page, Page::Adjust(_))
            || (self.page == Page::Defaults && !self.saving_system());
        let footer = h_flex()
            .border_t_1()
            .border_color(tone(LINE))
            .bg(tone(0xfafbfd))
            .rounded_b(px(15.))
            .px(px(24.))
            .py(px(if compact { 9. } else { 15. }))
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    .text_color(tone(SUB))
                    .text_size(px(12.))
                    .child(footnote),
            )
            .when(!immediate && !matches!(self.page, Page::Log(_)), |el| {
                el.child(
                    Button::new("cancel-form")
                        .ghost()
                        .label(tr("取消", "Cancel"))
                        .on_click(cx.listener(|this, _, w, cx| this.cancel(w, cx))),
                )
            })
            .child(
                Button::new("accept")
                    .min_w(px(88.))
                    .when(immediate, |b| b.ghost().icon(icon("arrow-left", 15.)))
                    .when(
                        !immediate && !matches!(self.page, Page::Forget { .. }),
                        |b| primary(b, cx),
                    )
                    .label(action)
                    .when(matches!(self.page, Page::Forget { .. }), |b| b.danger())
                    .on_click(cx.listener(|this, _, w, cx| this.submit(w, cx))),
            );
        let panel = v_flex()
            .flex_shrink_0()
            .w(px(668.))
            .bg(tone(0xffffff))
            .border_1()
            .border_color(tone(LINE))
            .rounded(px(16.))
            .overflow_hidden()
            .child(heading)
            .child(div().px(px(26.)).py(px(4.)).child(content))
            .when_some(self.error.clone(), |s, msg| {
                s.child(
                    h_flex()
                        .px(px(26.))
                        .py(px(9.))
                        .gap(px(8.))
                        .bg(tone(0xfff4f2))
                        .text_color(tone(RED))
                        .text_size(px(13.))
                        .child(icon("circle-alert", 15.))
                        .child(div().flex_1().child(msg)),
                )
            })
            .child(footer);
        v_flex()
            .id("edit")
            .bg(tone(BG))
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .items_center()
            .child(div().flex_1().min_h(px(12.)))
            .child(panel.with_animation("form-in", reveal(165), |el, t| {
                el.opacity(0.45 + 0.55 * t).mt(px(9. * (1. - t)))
            }))
            .child(div().flex_1().min_h(px(12.)))
    }
}
