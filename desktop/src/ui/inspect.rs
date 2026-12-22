//! 只在用户主动检查时请求响应头。检查结果绑定当前 URL，不覆盖手动输入。
use super::*;
use crate::files::{Category, copy_path};
use anyhow::Result;
use std::path::Path;

#[derive(Clone, Copy)]
pub(super) enum Conflict {
    Task(usize),
    Disk,
    Checkpoint,
}

#[derive(Default)]
pub(super) struct Inspection {
    source: String,
    pub pending: Option<Task<()>>,
    info: Option<boltflow::FileInfo>,
    pub conflict: Option<Conflict>,
}

fn same_link(previous: &str, current: &str) -> bool {
    // 片段不发送给服务器。保留查询参数，避免把带不同资源 ID 的链接合并。
    let base = |s: &str| s.find('#').unwrap_or(s.len());
    previous[..base(previous)] == current[..base(current)]
}

// 跟随手填名称和最终输出后缀。中间输入无效时暂不显示分类，避免回显旧文件类型。
fn preview_category(source: &str, typed: &str, suggested: Option<&str>) -> Option<Category> {
    let url = super::form::parse_url(source).ok()?;
    let name = match typed.trim() {
        "" => suggested.unwrap_or_default(),
        manual => manual,
    };
    let output = super::form::output_name(&url, name).ok()?;
    Some(Category::of(Path::new(&output)))
}

impl Desktop {
    fn conflict_for(&self, task: &FileTask) -> Result<Option<Conflict>> {
        if let Some(row) = self.queue.rows.iter().find(|row| {
            let matches = row.file.linked_urls().any(|url| same_link(url, &task.url))
                || row
                    .file
                    .path
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&task.path.to_string_lossy());
            matches && (row.file.state != State::Complete || row.file.path.is_file())
        }) {
            return Ok(Some(Conflict::Task(row.id)));
        }
        Ok(task.path.try_exists()?.then_some(Conflict::Disk))
    }

    pub(super) fn add_checked(
        &mut self,
        mut task: FileTask,
        copy: bool,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Option<usize>> {
        if copy {
            let occupied = |p: &Path| {
                self.queue.rows.iter().any(|r| {
                    r.file
                        .path
                        .to_string_lossy()
                        .eq_ignore_ascii_case(&p.to_string_lossy())
                })
            };
            if task.path.try_exists()?
                || boltflow::partial_path(&task.path)?.try_exists()?
                || occupied(&task.path)
            {
                task.path = copy_path(&task.path, occupied)?;
            }
        }
        let conflict = if copy {
            None
        } else {
            self.conflict_for(&task)?
        };
        let conflict = if let Some(conflict) = conflict {
            conflict
        } else if let Some(id) = self.queue.add(task)? {
            return Ok(Some(id));
        } else {
            Conflict::Checkpoint
        };
        if self.page == Page::Home {
            self.open_form(None, w, cx);
        }
        self.inspection.source = self.url.read(cx).value().trim().to_owned();
        self.inspection.conflict = Some(conflict);
        self.error = None;
        cx.notify();
        Ok(None)
    }

    pub(super) fn reset_inspection(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        self.inspection = Inspection::default();
        self.name.update(cx, |input, cx| {
            input.set_placeholder(tr("自动识别文件名", "Use file name from URL"), w, cx)
        });
    }

    pub(super) fn check_preview_url(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.inspection.source != self.url.read(cx).value().trim() {
            self.reset_inspection(w, cx);
            self.error = None;
        }
        cx.notify();
    }

    pub(super) fn inspect_form(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.page == Page::Home {
            self.open_form(None, w, cx);
        }
        let source = self.url.read(cx).value().trim().to_owned();
        let url = match super::form::parse_url(&source) {
            Err(e) => {
                self.error = Some(e.to_string());
                cx.notify();
                return;
            }
            Ok(v) => v,
        };
        self.reset_inspection(w, cx);
        self.inspection.source = source.clone();
        self.inspection.conflict = None;
        self.error = None;
        let network = self.queue.preferences.network.clone();
        let job = self.queue.runtime.spawn(boltflow::inspect(url, network));
        self.inspection.pending = Some(cx.spawn_in(w, async move |weak, cx| {
            let result = job.await.map_err(anyhow::Error::from).and_then(|v| v);
            let _ = weak.update_in(cx, |this, w, cx| {
                this.inspection.pending = None;
                if this.page != Page::New || this.url.read(cx).value().trim() != source {
                    return;
                }
                match result {
                    Ok(info) => {
                        if let Some(name) = info.filename.clone() {
                            this.name
                                .update(cx, |input, cx| input.set_placeholder(name, w, cx));
                        }
                        this.inspection.info = Some(info);
                    }
                    Err(e) => {
                        this.error = Some(
                            boltflow::Issue::from_error(&e)
                                .map_or_else(|| e.to_string(), |issue| issue.to_string()),
                        )
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn inspected_name(&self, url: &str) -> Option<&str> {
        if url.trim() != self.inspection.source {
            return None;
        }
        self.inspection.info.as_ref()?.filename.as_deref()
    }

    pub(super) fn inspect_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("inspect-url")
            .small()
            .ghost()
            .icon(icon("file-search", 16.))
            .accessibility_label(tr("检查链接", "Inspect link"))
            .tooltip(tr(
                "检查文件名、大小和续传支持",
                "Check file name, size and resume support",
            ))
            .when(self.page == Page::New, |b| {
                b.label(if self.inspection.pending.is_some() {
                    tr("检查中", "Checking")
                } else {
                    tr("检查链接", "Inspect link")
                })
            })
            .disabled(self.inspection.pending.is_some())
            .on_click(cx.listener(|this, _, w, cx| this.inspect_form(w, cx)))
    }

    pub(super) fn preview_fields(&self, mut fields: Div, cx: &mut Context<Self>) -> Div {
        if let Some(info) = &self.inspection.info {
            let size = info
                .size
                .map(bytes)
                .unwrap_or_else(|| tr("大小未知", "Size unknown").into());
            let resume =
                if Url::parse(&self.inspection.source).is_ok_and(|url| boltflow::is_hls(&url)) {
                    tr("按分片续传", "Resume by segment")
                } else if info.may_restart {
                    tr("续传视服务器而定", "Resume depends on server")
                } else if info.resumable {
                    tr("支持续传", "Resumable")
                } else {
                    tr("不支持续传", "No resume")
                };
            let category = preview_category(
                &self.inspection.source,
                &self.name.read(cx).value(),
                info.filename.as_deref(),
            );
            let summary = match category {
                Some(kind) => format!("{}  ·  {size}  ·  {resume}", kind.label()),
                None => format!("{size}  ·  {resume}"),
            };
            fields = fields.child(
                div()
                    .id("preview-meta")
                    .role(Role::Label)
                    .aria_label(summary.clone())
                    .aria_value(summary.clone())
                    .pl(px(100.))
                    .text_size(px(12.))
                    .text_color(tone(SUB))
                    .child(summary),
            );
        }
        if let Some(conflict) = self.inspection.conflict {
            let label = match conflict {
                Conflict::Task(_) => tr(
                    "列表中已有相同链接或文件。",
                    "This link or file is already listed.",
                ),
                Conflict::Disk => tr("文件已存在。", "The file already exists."),
                Conflict::Checkpoint => tr(
                    "同名断点无法复用，原进度已保留。",
                    "Saved progress cannot be reused. It will be kept.",
                ),
            };
            fields = fields.child(
                h_flex()
                    .gap(px(6.))
                    .w_full()
                    .child(
                        div()
                            .text_color(tone(SUB))
                            .text_size(px(12.))
                            .flex_1()
                            .child(label),
                    )
                    .when_some(
                        match conflict {
                            Conflict::Task(id) => Some(id),
                            _ => None,
                        },
                        |row, id| {
                            row.child(
                                Button::new("existing")
                                    .small()
                                    .ghost()
                                    .label(tr("查看已有任务", "View task"))
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        this.reset_inspection(w, cx);
                                        this.show_list(Tab::All, Some(id), w, cx);
                                    })),
                            )
                        },
                    )
                    .child(
                        Button::new("as-copy")
                            .small()
                            .label(tr("另存副本", "Save a copy"))
                            .on_click(cx.listener(|this, _, w, cx| this.submit_copy(w, cx))),
                    ),
            );
        }
        fields
    }

    #[cfg(windows)]
    pub(super) fn receive_links(&mut self, text: String, w: &mut Window, cx: &mut Context<Self>) {
        self.tray.show();
        w.activate_window();
        let many = text.lines().count() > 1;
        match self.page {
            Page::Batch => {
                self.batch.update(cx, |field, cx| {
                    let current = field.value();
                    field.set_value(
                        format!("{}\n{text}", current.trim_end())
                            .trim_start()
                            .to_owned(),
                        w,
                        cx,
                    );
                });
            }
            Page::New if self.url.read(cx).value().trim().is_empty() && !many => {
                self.url
                    .update(cx, |field, cx| field.set_value(text, w, cx));
            }
            Page::Home | Page::List if many => self.paste_batch(text, w, cx),
            Page::Home if self.link.read(cx).value().trim().is_empty() => {
                self.link.update(cx, |field, cx| {
                    field.set_value(text, w, cx);
                    field.focus(w, cx)
                });
            }
            Page::Home | Page::List => {
                self.open_form(None, w, cx);
                self.url
                    .update(cx, |field, cx| field.set_value(text, w, cx));
            }
            _ => {
                self.error = Some(
                    tr(
                        "请先完成当前编辑，再拖入链接。",
                        "Finish editing before dropping a link.",
                    )
                    .into(),
                )
            }
        }
        cx.notify();
    }
}
