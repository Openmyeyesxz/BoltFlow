//! 批量导入和定时计划。预览与提交共用同一份草稿，先核对整批输入再交给队列。
use super::*;
use anyhow::{Context as _, Result, ensure};
use gpui_kit::base::input::Position;

// 链接、文件名和传输参数保留在原控件中。只暂存批量页也能修改的字段，
// 定时按原文保存，取消时不解析或改写尚未填完的时间。
pub(super) struct SingleDraft {
    folder: PathBuf,
    start: String,
    stop: String,
    error: Option<String>,
}

fn import(path: &std::path::Path) -> Result<String> {
    let input = std::fs::read_to_string(path)
        .context(tr("请使用 UTF-8 文本文件", "Choose a UTF-8 text file"))?;
    let text = input.trim_start_matches('\u{feff}');
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("csv"))
    {
        return Ok(text.to_owned());
    }
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());
    let mut urls = Vec::new();
    let mut col = 0;
    for (i, record) in reader.records().enumerate() {
        let record = record?;
        if i == 0 {
            if let Some(index) = record.iter().position(|s| {
                matches!(
                    s.to_ascii_lowercase().as_str(),
                    "url" | "link" | "链接" | "下载链接"
                )
            }) {
                col = index;
                continue;
            }
        }
        let value = record
            .get(col)
            .with_context(|| local_format!("第 {} 行缺少链接", "Missing URL on line {}", i + 1))?;
        if !value.is_empty() {
            urls.push(value.to_owned());
        }
    }
    Ok(urls.join("\n"))
}

impl Desktop {
    pub(super) fn set_times(&self, times: Schedule, w: &mut Window, cx: &mut Context<Self>) {
        for (field, ts) in [(&self.start_at, times.start), (&self.stop_at, times.stop)] {
            field.update(cx, |s, cx| {
                s.set_value(ts.map(plan::display).unwrap_or_default(), w, cx)
            });
        }
    }
    pub(super) fn times(&self, cx: &App) -> Result<Schedule> {
        Schedule::parse(
            &self.start_at.read(cx).value(),
            &self.stop_at.read(cx).value(),
        )
    }
    pub(super) fn open_plan(&mut self, id: usize, w: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.queue.find(id) else {
            return;
        };
        self.set_times(row.file.schedule, w, cx);
        self.return_to = Page::List;
        self.page = Page::Plan(id);
        self.error = None;
        let focus = if row.file.state.active() {
            &self.stop_at
        } else {
            &self.start_at
        };
        focus.update(cx, |s, cx| s.focus(w, cx));
        cx.notify();
    }
    pub(super) fn open_batch(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let first = if self.page == Page::New {
            self.single_draft = Some(SingleDraft {
                folder: self.folder.clone(),
                start: self.start_at.read(cx).value().to_string(),
                stop: self.stop_at.read(cx).value().to_string(),
                error: self.error.take(),
            });
            self.url.read(cx).value().trim().to_owned()
        } else {
            self.return_to = self.page;
            self.folder = self.queue.folder.clone();
            self.set_times(Schedule::default(), w, cx);
            String::new()
        };
        self.page = Page::Batch;
        self.error = None;
        self.batch.update(cx, |s, cx| {
            if first.is_empty() {
                s.set_value("", w, cx);
                s.focus(w, cx);
            } else {
                s.set_value(format!("{first}\n"), w, cx);
                s.set_cursor_position(Position::new(1, 0), w, cx);
            }
        });
        cx.notify();
    }
    pub(super) fn restore_single(&mut self, w: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(draft) = self.single_draft.take() else {
            return false;
        };
        self.page = Page::New;
        self.folder = draft.folder;
        self.error = draft.error;
        self.start_at
            .update(cx, |s, cx| s.set_value(draft.start, w, cx));
        self.stop_at
            .update(cx, |s, cx| s.set_value(draft.stop, w, cx));
        self.url.update(cx, |s, cx| s.focus(w, cx));
        cx.notify();
        true
    }
    pub(super) fn paste_batch(&mut self, text: String, w: &mut Window, cx: &mut Context<Self>) {
        self.open_batch(w, cx);
        self.batch.update(cx, |s, cx| s.set_value(text, w, cx));
    }
    fn pick_batch(&self, cx: &mut Context<Self>) {
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr("导入 TXT / CSV", "Import TXT / CSV").into()),
        });
        cx.spawn(async move |view, cx| {
            let Ok(Ok(Some(paths))) = selection.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let result = cx
                .background_executor()
                .spawn(async move { import(&path) })
                .await;
            let _ = view.update(cx, |this, cx| {
                if this.page != Page::Batch {
                    return;
                }
                match result {
                    Ok(text) => {
                        let old = this.batch.read(cx).value();
                        let merged = if old.trim().is_empty() {
                            text
                        } else {
                            format!("{old}\n{text}")
                        };
                        let input = this.batch.clone();
                        let _ = this.main.update(cx, move |_, window, cx| {
                            input.update(cx, |s, cx| s.set_value(merged, window, cx))
                        });
                        this.error = None;
                    }
                    Err(e) => this.error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }
    pub(super) fn submit_batch(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let plan = self.times(cx)?;
        let raw = self.batch.read(cx).value();
        let mut files = Vec::new();
        for (i, line) in raw.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let file = self
                .make_file(
                    line.trim(),
                    "",
                    self.folder.clone(),
                    self.queue.defaults,
                    plan,
                )
                .map_err(|e| {
                    anyhow::anyhow!(local_format!("第 {} 行：{e}", "Line {} · {e}", i + 1))
                })?;
            files.push(file);
        }
        ensure!(
            !files.is_empty(),
            tr("请粘贴链接或导入文本文件", "Paste links or import a file")
        );
        let (count, duplicates) = self.queue.batch(files)?;
        self.single_draft = None;
        let summary = if duplicates == 0 {
            local_format!("已加入 {count} 个任务", "Added · {count}")
        } else {
            local_format!(
                "已加入 {count} 个任务，跳过 {duplicates} 条重复链接",
                "Added · {count}   Duplicates skipped · {duplicates}"
            )
        };
        self.confirm(summary, cx);
        self.tab = Tab::All;
        self.selected = None;
        self.filter_open = false;
        self.category = None;
        self.return_to = Page::List;
        Ok(())
    }
    pub(super) fn time_fields(&self, active: bool) -> Div {
        v_flex()
            .gap(px(8.))
            .w_full()
            .child(
                h_flex()
                    .w_full()
                    .gap(px(10.))
                    .child(icon("clock-3", 16.).text_color(tone(SUB)))
                    .child(tr("开始", "Start"))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.start_at).cleanable(true).disabled(active)),
                    )
                    .child(tr("暂停", "Pause"))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.stop_at).cleanable(true)),
                    ),
            )
            .child(div().text_size(px(12.)).text_color(tone(SUB)).child(tr(
                "按本地时间执行一次。可填 23:00 或 2027-01-01 23:00，需保持程序运行。",
                "Local time, once. Use 23:00 or 2027-01-01 23:00. Keep BoltFlow running.",
            )))
    }
    pub(super) fn batch_body(&self, cx: &mut Context<Self>) -> Div {
        let value = self.batch.read(cx).value();
        let count = value.lines().filter(|line| !line.trim().is_empty()).count();
        v_flex()
            .py(px(12.))
            .gap(px(12.))
            .child(
                h_flex()
                    .justify_between()
                    .child(local_format!(
                        "下载链接  ·  {count} 条",
                        "Links  ·  {count}"
                    ))
                    .child(
                        Button::new("import")
                            .small()
                            .icon(icon("file-text", 15.))
                            .label(tr("导入 TXT / CSV", "Import TXT / CSV"))
                            .on_click(cx.listener(|this, _, _, cx| this.pick_batch(cx))),
                    ),
            )
            .child(Textarea::new(&self.batch).h(px(132.)))
            .child(
                h_flex()
                    .gap(px(12.))
                    .child(tr("保存到", "Save to"))
                    .child(self.folder_control(cx)),
            )
            .child(self.time_fields(false))
    }
}
