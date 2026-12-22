//! 一个任务一行。展开详情时才绘制该任务的速度曲线，曲线取自实际采样。
use super::selection::DragTask;
use super::*;
use gpui_kit::component::menu::ContextMenuExt;
use std::rc::Rc;

const ROW_HEIGHT: f32 = 62.;
const VIRTUAL_THRESHOLD: usize = 64;

// 排序后仍能直接用索引取行，避免滚动到后半段时每个可见项都遍历一次队列。
#[derive(Clone, Copy)]
struct TaskSlot {
    id: usize,
    index: usize,
    rank: usize,
}

// 只保存队列索引和显示顺序，进度、网速与详情始终取当前行的值。
pub(super) struct TaskIndex {
    revision: u64,
    filter: (Tab, Option<Category>, String),
    counts: [usize; 5],
    active: Vec<usize>,
    slots: Vec<TaskSlot>,
}

impl TaskIndex {
    fn for_queue(
        previous: Option<&Rc<Self>>,
        queue: &Queue,
        tab: Tab,
        category: Option<Category>,
        search: &str,
    ) -> Rc<Self> {
        let term = search.trim();
        if let Some(old) = previous
            && old.revision == queue.list_revision
            && old.filter.0 == tab
            && old.filter.1 == category
            && old.filter.2 == term
        {
            return old.clone();
        }

        // 工具栏按整个队列计数，分类与搜索只影响显示的行。
        let mut counts = [0; 5];
        let mut active = Vec::new();
        let mut waiting = false;
        counts[Tab::All as usize] = queue.rows.len();
        for (index, row) in queue.rows.iter().enumerate() {
            let state = row.file.state;
            if state.active() {
                active.push(index);
            }
            waiting |= state == State::Waiting;
            counts[Tab::of(state) as usize] += 1;
        }
        let slots = Self::filtered_rows(
            &queue.rows,
            tab,
            category,
            &term.to_lowercase(),
            waiting,
            counts[tab as usize],
        );
        Rc::new(Self {
            revision: queue.list_revision,
            filter: (tab, category, term.to_owned()),
            counts,
            active,
            slots,
        })
    }

    pub(super) fn count(&self, tab: Tab) -> usize {
        self.counts[tab as usize]
    }

    pub(super) fn total_speed(&self, rows: &[Row]) -> Option<f64> {
        (!self.active.is_empty()).then(|| self.active.iter().map(|&index| rows[index].speed).sum())
    }
}

struct TaskViewport {
    list: ListState,
    index: Option<Rc<TaskIndex>>,
    expanded: Option<usize>,
    selected: Option<usize>,
}

impl TaskViewport {
    fn sync(&mut self, index: &Rc<TaskIndex>, selected: Option<usize>) {
        if self.selected == selected
            && self
                .index
                .as_ref()
                .is_some_and(|old| Rc::ptr_eq(old, index))
        {
            return;
        }
        let slots = &index.slots;
        let previous = self.index.as_deref();
        let expanded = selected.and_then(|id| slots.iter().position(|item| item.id == id));
        let filter_changed = previous.is_none_or(|old| old.filter != index.filter);
        if filter_changed || previous.is_none_or(|old| old.slots.len() != slots.len()) {
            // 插入或删除记录时尽可能保留当前可见任务；切换筛选条件时返回列表顶部。
            let old = self.list.logical_scroll_top();
            self.list
                .reset_with_uniform_height(slots.len(), px(ROW_HEIGHT));
            if !filter_changed && old.item_ix > 0 {
                let anchor = previous
                    .and_then(|view| view.slots.get(old.item_ix))
                    .and_then(|item| slots.iter().position(|slot| slot.id == item.id))
                    .unwrap_or(old.item_ix.min(slots.len() - 1));
                self.list.scroll_to(ListOffset {
                    item_ix: anchor,
                    ..old
                });
            }
        } else if self.expanded != expanded {
            // 离开视口的详情行也需要重置缓存高度。
            for index in [self.expanded, expanded].into_iter().flatten() {
                self.list.remeasure_items(index..index + 1);
            }
        }
        if let Some(index) = expanded
            && filter_changed
        {
            self.list.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(0.),
            });
        }
        self.expanded = expanded;
        self.selected = selected;
        self.index = Some(index.clone());
    }
}


pub(super) fn file_icon(name: &str) -> (&'static str, u32) {
    match name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "zip" | "7z" | "gz" | "zst" | "tar" | "rar" | "xz" => ("file-archive", 0x9a6b2a),
        "iso" | "dmg" | "img" => ("disc-3", 0x5e6d94),
        "png" | "jpg" | "webp" | "svg" => ("file-image", 0x128070),
        "wav" | "mp3" | "flac" => ("music", 0x725cb0),
        "mp4" | "mkv" | "mov" | "ts" | "webm" => ("film", 0x725cb0),
        "exe" | "msi" | "app" => ("app-window", BLUE),
        "pdf" | "csv" | "txt" | "docx" => ("file-text", 0x46739c),
        _ => ("file", SUB),
    }
}

pub(super) fn retry_label(row: &Row) -> String {
    countdown(row.reconnect_seconds().unwrap_or_default())
}

pub(super) fn countdown(seconds: u64) -> String {
    if seconds == 0 {
        tr("正在重试", "Retrying").into()
    } else {
        local_format!("{seconds} 秒后重试", "Retry in {seconds}s")
    }
}

pub(super) fn remaining(row: &Row) -> String {
    if let Some(at) = row.file.schedule.start {
        return plan::display(at).chars().skip(5).collect();
    }
    if row.file.state == State::Reconnecting {
        return retry_label(row);
    }
    row.eta_seconds().map_or_else(|| "—".into(), duration_label)
}

pub(super) fn duration_label(secs: u64) -> String {
    if secs < 60 {
        local_format!("{secs}秒", "{secs}s")
    } else if secs < 3600 && secs % 60 != 0 {
        local_format!("{}分{}秒", "{}m {}s", secs / 60, secs % 60)
    } else if secs < 3600 {
        local_format!("{}分钟", "{}m", secs / 60)
    } else {
        let minutes = secs.div_ceil(60);
        if minutes >= 6000 || minutes % 60 == 0 {
            local_format!("{}小时", "{}h", minutes.div_ceil(60))
        } else {
            local_format!("{}时{}分", "{}h {}m", minutes / 60, minutes % 60)
        }
    }
}

fn block_strip(row: &Row) -> Div {
    use boltflow::Block;
    let color = |s| match s {
        Block::Pending => 0xdce4ee,
        Block::Saved => GREEN,
        Block::Mixed => 0x79bcae,
        Block::Active => BLUE,
        Block::Failed => RED,
        Block::Retrying => 0xd48c21,
    };
    let mut legend = h_flex()
        .gap(px(12.))
        .text_size(px(12.))
        .text_color(tone(SUB))
        .child(format!(
            "{}   {} / {}",
            if row.file.segments.1 > 0 {
                tr("媒体分片", "Segments")
            } else {
                tr("下载分块", "Blocks")
            },
            row.parts.done,
            row.parts.count
        ));
    for (s, label) in [
        (Block::Pending, tr("等待", "Waiting")),
        (Block::Active, tr("下载中", "Active")),
        (Block::Saved, tr("已写入", "Saved")),
        (Block::Mixed, tr("部分写入", "Partial")),
        (Block::Retrying, tr("重试", "Retry")),
        (Block::Failed, tr("失败", "Failed")),
    ] {
        if row.parts.cells.contains(&s) {
            legend = legend.child(
                h_flex()
                    .gap(px(4.))
                    .child(div().size(px(7.)).rounded(px(2.)).bg(tone(color(s))))
                    .child(label),
            );
        }
    }
    v_flex()
        .gap(px(6.))
        .w_full()
        .child(legend.flex_wrap())
        .child(
            h_flex().w_full().gap(px(1.)).children(
                row.parts
                    .cells
                    .iter()
                    .map(|&v| div().flex_1().h(px(7.)).rounded(px(1.)).bg(tone(color(v)))),
            ),
        )
}

fn chart(row: &Row) -> Div {
    v_flex()
        .w(px(210.))
        .flex_shrink_0()
        .gap(px(6.))
        .child(
            h_flex()
                .justify_between()
                .child(tr("速度变化", "Speed"))
                .child(local_format!(
                    "最近 {} 秒",
                    "Last {}s",
                    row.rates().len().min(Row::VISIBLE_RATES)
                )),
        )
        .child(super::speed::plot(row, 50., BLUE))
}

impl Desktop {
    pub(super) fn categories(&self, cx: &mut Context<Self>) -> Div {
        let mut line = h_flex()
            .px(px(20.))
            .h(px(40.))
            .gap(px(6.))
            .flex_shrink_0()
            .border_b_1()
            .border_color(tone(LINE));
        let types = std::iter::once(None).chain(Category::ALL.into_iter().map(Some));
        for (i, category) in types.enumerate() {
            line = line.child(
                Button::new(("category", i))
                    .small()
                    .ghost()
                    .label(
                        category
                            .map(Category::label)
                            .unwrap_or(tr("所有类型", "All types")),
                    )
                    .when(self.category == category, |b| {
                        b.bg(tone(0xdbeafe)).text_color(tone(BLUE))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.category = category;
                        this.selected = None;
                        this.selection.clear();
                        cx.notify();
                    })),
            );
        }
        line
    }

    pub(super) fn operate(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(row) = self.queue.change(id) else {
            return;
        };
        match row.file.state {
            State::Running | State::Waiting | State::Scheduled | State::Reconnecting => {
                self.request_pause([id].into(), cx);
                return;
            }
            State::Pausing | State::Paused | State::Failed => row.resume(),
            State::Complete => {
                if row.file.path.is_file() {
                    cx.reveal_path(&row.file.path);
                } else {
                    self.queue.notice =
                        Some(tr("文件已被移动或删除", "File moved or deleted").into());
                    cx.notify();
                }
                return;
            }
        }
        self.queue.schedule();
        cx.notify();
    }

    pub(super) fn retry_now(&mut self, id: usize, cx: &mut Context<Self>) {
        // 倒计时到点后原来的点击事件仍可能在队列里，此时不能把已恢复的任务暂停。
        if let Some(row) = self.queue.change(id)
            && row.file.state == State::Reconnecting
        {
            row.resume();
            self.queue.schedule();
            cx.notify();
        }
    }

    pub(super) fn row_action(state: State) -> (&'static str, &'static str) {
        match state {
            State::Running | State::Waiting | State::Scheduled | State::Reconnecting => {
                ("pause", tr("暂停", "Pause"))
            }
            State::Pausing | State::Paused => ("play", tr("继续下载", "Resume")),
            State::Complete => ("folder-open", tr("显示文件位置", "Show in folder")),
            State::Failed => ("refresh-cw", tr("重试", "Retry")),
        }
    }

    fn row(&self, row: &Row, rank: usize, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let id = row.id;
        let selected = self.selected == Some(id);
        let marked = self.selection.contains(id);
        let state = row.file.state;
        let (action, hint) = Self::row_action(state);
        let ink = match state {
            State::Complete => GREEN,
            State::Failed => RED,
            State::Running => BLUE,
            _ => SUB,
        };
        let name = row.file.name();
        let (glyph, color) = file_icon(&name);
        let total = row.file.total;
        let speed = if state == State::Running && row.speed > 0. {
            format!("{}/s", bytes(row.speed as u64))
        } else {
            "—".into()
        };
        let percent = row.fraction();
        let shown = progress_width(row, window, cx);
        let expanded = motion::transition(
            (id, "detail-height"),
            if selected { 1.0_f32 } else { 0. },
            transition(180),
            window,
            cx,
        );
        let size = if state == State::Complete {
            bytes(total)
        } else if row.file.segments.1 > 0 {
            bytes(row.received)
        } else if total == 0 {
            local_format!("{} / 未知", "{} / Unknown", bytes(row.received))
        } else {
            format!("{} / {}", bytes(row.received), bytes(total))
        };
        let status = if rank > 0 {
            local_format!("排队中 · {rank}", "Queued · {rank}")
        } else if state == State::Failed
            && let Some(issue) = row.file.issue
        {
            issue.label()
        } else if row.checking {
            tr("核对断点", "Verifying").into()
        } else if state == State::Running && row.file.segments.1 > 0 {
            local_format!(
                "{} / {} 片",
                "{} / {} segments",
                row.file.segments.0,
                row.file.segments.1
            )
        } else if state == State::Running && total > 0 {
            if row.received == total {
                tr("写入中", "Saving").into()
            } else {
                format!("{:.1}%", (percent * 1000.).floor() / 10.)
            }
        } else {
            state.name().into()
        };
        let owner = cx.weak_entity();
        let drag_name = name.clone();
        let line =
            h_flex()
                .id(("row", id))
                .h(px(ROW_HEIGHT))
                .w_full()
                .px(px(21.))
                .flex_shrink_0()
                .border_b_1()
                .border_color(tone(LINE))
                .cursor_pointer()
                .bg(tone(if selected || marked { TINT } else { 0xffffff }))
                .when(!selected && !marked, |s| s.hover(|s| s.bg(tone(SURFACE))))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .pr(px(20.))
                        .gap(px(9.))
                        .child(
                            Button::new(("choose-task", id))
                                .small()
                                .ghost()
                                .size(px(26.))
                                .icon(
                                    icon(
                                        if marked {
                                            "square-check"
                                        } else if !self.selection.is_empty() {
                                            "square"
                                        } else {
                                            glyph
                                        },
                                        20.,
                                    )
                                    .text_color(tone(if marked { BLUE } else { color })),
                                )
                                .accessibility_label(tr("选择任务", "Select download"))
                                .tooltip(tr("选择任务 · Ctrl / Shift", "Select · Ctrl / Shift"))
                                .on_click(cx.listener(move |this, event, w, cx| {
                                    cx.stop_propagation();
                                    this.click_row(id, event, true, w, cx);
                                })),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(3.))
                                .child(
                                    div()
                                        .text_ellipsis()
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(tone(SUB))
                                        .text_ellipsis()
                                        .child(size),
                                ),
                        ),
                )
                .child(
                    v_flex()
                        .w(px(140.))
                        .gap(px(6.))
                        .pr(px(30.))
                        .child(
                            h_flex()
                                .gap(px(4.))
                                .text_color(tone(ink))
                                .text_size(px(13.))
                                .when(rank > 0, |el| el.child(icon("grip-vertical", 14.)))
                                .child(status),
                        )
                        .when(
                            (total > 0 || row.file.segments.1 > 0) && state != State::Complete,
                            |el| {
                                el.child(
                                    div()
                                        .w_full()
                                        .h(px(4.))
                                        .rounded_full()
                                        .bg(tone(0xdce4ee))
                                        .child(
                                            div()
                                                .w(relative(shown))
                                                .h_full()
                                                .rounded_full()
                                                .bg(tone(ink)),
                                        ),
                                )
                            },
                        ),
                )
                .child(div().w(px(108.)).text_size(px(13.)).child(speed))
                .child(
                    div()
                        .id(("remaining", id))
                        .w(px(112.))
                        .text_size(px(13.))
                        .text_color(tone(SUB))
                        .when(state == State::Reconnecting, |s| {
                            s.cursor_pointer()
                                .text_color(tone(BLUE))
                                .hover(|s| s.underline())
                                .role(Role::Button)
                                .aria_label(tr("立即重试", "Retry now"))
                                .aria_value(retry_label(row))
                                .tooltip(|w, cx| {
                                    component::tooltip::Tooltip::new(tr("立即重试", "Retry now"))
                                        .build(w, cx)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.retry_now(id, cx);
                                }))
                        })
                        .child(remaining(row)),
                )
                .child(
                    h_flex()
                        .w(px(74.))
                        .justify_end()
                        .gap(px(4.))
                        .child(
                            Button::new(("action", id))
                                .ghost()
                                .small()
                                .icon(icon(action, 17.))
                                .tooltip(hint)
                                .accessibility_label(hint)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.operate(id, cx);
                                })),
                        )
                        .child(
                            Button::new(("detail", id))
                                .ghost()
                                .small()
                                .icon(
                                    icon("chevron-down", 16.)
                                        .rotate(radians(expanded * std::f32::consts::PI)),
                                )
                                .tooltip(tr("任务详情", "Download details"))
                                .accessibility_label(tr("任务详情", "Download details"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.select(id, cx);
                                })),
                        ),
                )
                .when(rank > 0, |el| {
                    el.cursor_grab()
                        .on_drag(
                            DragTask {
                                id,
                                name: drag_name,
                            },
                            |drag, _, _, cx| {
                                cx.stop_propagation();
                                cx.new(|_| drag.clone())
                            },
                        )
                        .drag_over::<DragTask>(|s, _, _, _| {
                            s.bg(tone(TINT)).border_color(tone(BLUE))
                        })
                        .on_drop(cx.listener(move |this, drag: &DragTask, _, cx| {
                            this.queue.reorder_waiting(drag.id, Some(id));
                            cx.notify();
                        }))
                })
                .on_click(
                    cx.listener(move |this, event, w, cx| this.click_row(id, event, false, w, cx)),
                )
                .context_menu(move |menu, _, cx| {
                    let Some(view) = owner.upgrade() else {
                        return menu;
                    };
                    view.read(cx).row_menu(menu, id, owner.clone(), cx)
                });
        v_flex()
            .flex_shrink_0()
            .child(line)
            .when(expanded > 0., |el| {
                el.child(MotionReveal::new(
                    ("expand", id),
                    expanded,
                    self.details(row, cx).opacity(expanded).into_any_element(),
                ))
            })
    }

    pub(super) fn select(&mut self, id: usize, cx: &mut Context<Self>) {
        self.selection.clear();
        self.selected = if self.selected == Some(id) {
            None
        } else {
            Some(id)
        };
        cx.notify();
    }

    fn details(&self, row: &Row, cx: &mut Context<Self>) -> Div {
        let id = row.id;
        let file = &row.file;
        let rate = if file.limit == 0 {
            tr("不限速", "Unlimited").into()
        } else {
            local_format!("限速 {} KiB/s", "Cap {} KiB/s", file.limit)
        };
        let source = Url::parse(&file.url)
            .ok()
            .and_then(|url| url.host_str().map(String::from))
            .unwrap_or_default();
        let destination = file.path.to_string_lossy().to_string();
        let resume = match row.resumable {
            _ if file.state == State::Complete => tr("已写入磁盘", "Saved to disk").into(),
            _ if row.ready_to_save() => {
                tr("数据已齐，继续即可保存", "Ready to save. Resume to finish").into()
            }
            _ if row.checking => local_format!(
                "核对中 {} / {}",
                "Verifying {} / {}",
                bytes(row.checked_bytes),
                bytes(file.saved)
            ),
            _ if row.file.segments.1 > 0 => local_format!(
                "已保存 {} / {} 片",
                "Saved {} / {} segments",
                row.file.segments.0,
                row.file.segments.1
            ),
            _ if Url::parse(&file.url).is_ok_and(|url| boltflow::is_hls(&url)) => {
                tr("按分片续传", "Resume by segment").into()
            }
            _ if row.file.may_restart => local_format!(
                "已保存 {}，服务器可能要求重传",
                "{} saved · Server may require a restart",
                bytes(file.saved)
            ),
            Some(true) => local_format!("已保存 {}", "{} saved", bytes(file.saved)),
            Some(false) => tr(
                "单流，暂停后需从头下载",
                "Single stream · Restarts on resume",
            )
            .into(),
            None => tr("开始时核对文件版本", "Version checked on start").into(),
        };
        let info = v_flex()
            .w_full()
            .min_w_0()
            .gap(px(7.))
            .child(h_flex().gap(px(9.)).child(icon("globe", 14.)).child(
                div().text_ellipsis().child(format!(
                    "{source}    ·    {}",
                    Category::of(&file.path).label()
                )),
            ))
            .child(
                h_flex().gap(px(9.)).child(icon("folder", 14.)).child(
                    div()
                        .id(("full-path", id))
                        .flex_1()
                        .min_w_0()
                        .text_ellipsis()
                        .child(destination.clone())
                        .tooltip(move |w, cx| {
                            component::tooltip::Tooltip::new(destination.clone()).build(w, cx)
                        }),
                ),
            )
            .when(
                !matches!(file.state, State::Complete | State::Failed),
                |el| {
                    el.child(h_flex().gap(px(9.)).child(icon("activity", 14.)).child(
                        local_format!(
                            "并发 {} / {}    ·    {rate}    ·    {resume}",
                            "{} / {} connections  ·  {rate}  ·  {resume}",
                            row.active,
                            file.connections
                        ),
                    ))
                },
            )
            .when(file.state == State::Failed && !file.error.is_empty(), |s| {
                let hint = file
                    .issue
                    .map_or(file.error.as_str(), |issue| issue.guidance())
                    .to_string();
                let diagnostic = file.error.clone();
                s.child(
                    h_flex()
                        .gap(px(9.))
                        .text_color(tone(RED))
                        .child(icon("circle-alert", 14.))
                        .child(
                            div()
                                .id(("failure-hint", id))
                                .flex_1()
                                .min_w_0()
                                .text_ellipsis()
                                .role(Role::Label)
                                .aria_label(tr("下载失败", "Download failed"))
                                .aria_value(hint.clone())
                                .child(hint)
                                .tooltip(move |w, cx| {
                                    component::tooltip::Tooltip::new(diagnostic.clone())
                                        .build(w, cx)
                                }),
                        ),
                )
            });
        let buttons = h_flex()
            .flex_wrap()
            .w_full()
            .gap(px(8.))
            .when(file.state == State::Complete, |el| {
                el.child(
                    Button::new(("open", id))
                        .small()
                        .ghost()
                        .icon(icon("external-link", 15.))
                        .label(tr("打开文件", "Open file"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(r) = this.queue.find(id) {
                                if r.file.path.is_file() {
                                    cx.open_with_system(&r.file.path);
                                } else {
                                    this.queue.notice = Some(
                                        tr("文件已被移动或删除", "File moved or deleted").into(),
                                    );
                                    cx.notify();
                                }
                            }
                        })),
                )
                .child(
                    Button::new(("redownload", id))
                        .small()
                        .ghost()
                        .icon(icon("rotate-ccw", 15.))
                        .label(tr("重新下载", "Download again"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            match this.queue.redownload(id) {
                                Ok(next) => this.show_list(Tab::All, Some(next), window, cx),
                                Err(e) => {
                                    this.queue.notice = Some(e.to_string());
                                    cx.notify();
                                }
                            }
                        })),
                )
            })
            .when(matches!(file.state, State::Paused | State::Failed), |el| {
                el.child(
                    Button::new(("renew", id))
                        .small()
                        .ghost()
                        .label(tr("更新链接", "Update URL"))
                        .icon(icon("link", 15.))
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.open_renew(id, window, cx)),
                        ),
                )
            })
            .when(file.state != State::Complete, |el| {
                el.child(
                    Button::new(("plan", id))
                        .small()
                        .ghost()
                        .label(tr("定时下载", "Schedule"))
                        .icon(icon("clock-3", 15.))
                        .disabled(file.state == State::Pausing)
                        .on_click(cx.listener(move |this, _, w, cx| this.open_plan(id, w, cx))),
                )
                .child(
                    Button::new(("edit", id))
                        .small()
                        .ghost()
                        .label(tr("传输设置", "Transfer"))
                        .icon(icon("sliders-horizontal", 15.))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_form(Some(id), window, cx)
                        })),
                )
            })
            .child(
                Button::new(("log", id))
                    .small()
                    .ghost()
                    .label(tr("任务日志", "Activity log"))
                    .icon(icon("logs", 15.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.return_to = Page::List;
                        this.page = Page::Log(id);
                        cx.notify();
                    })),
            )
            .when(file.state.removable(), |el| {
                el.child(div().flex_1()).child(
                    Button::new(("forget", id))
                        .small()
                        .ghost()
                        .icon(icon("trash", 15.))
                        .label(if file.state == State::Complete {
                            tr("移除记录", "Remove from history")
                        } else {
                            tr("移除任务", "Remove download")
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.return_to = Page::List;
                            this.page = Page::Forget {
                                id,
                                delete_file: false,
                            };
                            cx.notify();
                        })),
                )
            });
        h_flex()
            .pt(px(14.))
            .pb(px(12.))
            .pl(px(50.))
            .pr(px(24.))
            .gap(px(22.))
            .w_full()
            .bg(tone(0xf6f9fe))
            .text_size(px(13.))
            .text_color(tone(SUB))
            .border_b_1()
            .border_color(tone(LINE))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(11.))
                    .child(info)
                    .when(
                        file.schedule.start.is_some() || file.schedule.stop.is_some(),
                        |el| {
                            el.child(div().text_size(px(12.)).text_color(tone(SUB)).child(
                                local_format!("开始  {}      暂停  {}", "Start  {}    Pause  {}",
                                        file.schedule
                                            .start
                                            .map(plan::display)
                                            .unwrap_or(tr("已入队", "Queued").into()),
                                        file.schedule
                                            .stop
                                            .map(plan::display)
                                            .unwrap_or(tr("不自动暂停", "No stop time").into())
                                    ),
                            ))
                        },
                    )
                    .when(row.parts.count > 0, |el| el.child(block_strip(row)))
                    .child(buttons),
            )
            .when(row.rates().len() > 1 && file.state.active(), |s| {
                s.child(
                    div()
                        .pl(px(20.))
                        .border_l_1()
                        .border_color(tone(LINE))
                        .child(chart(row)),
                )
            })
    }

    fn current_index(&self, cx: &App) -> Rc<TaskIndex> {
        TaskIndex::for_queue(
            self.task_index.as_ref(),
            &self.queue,
            self.tab,
            self.category,
            &self.search.read(cx).value(),
        )
    }

    pub(super) fn prepare_list(&mut self, cx: &App) -> Rc<TaskIndex> {
        let index = self.current_index(cx);
        if self
            .task_index
            .as_ref()
            .is_none_or(|old| !Rc::ptr_eq(old, &index))
        {
            self.selection
                .retain_visible(index.slots.iter().map(|item| item.id));
            self.task_index = Some(index.clone());
        }
        index
    }

    pub(super) fn visible_rows(&self, cx: &App) -> impl Iterator<Item = &Row> {
        // 菜单和快捷键可能在下一次绘制前触发，同样按最新筛选条件取行。
        let index = self.current_index(cx);
        (0..index.slots.len()).map(move |i| &self.queue.rows[index.slots[i].index])
    }
}

impl TaskIndex {
    // 传输中的任务在前，等待区按引擎的派发顺序排列，其他记录仍然最新在前。
    // 先编号再筛选，避免搜索后把真实排在后面的任务标成第一位。
    fn filtered_rows(
        rows: &[Row],
        tab: Tab,
        category: Option<Category>,
        term: &str,
        waiting: bool,
        count: usize,
    ) -> Vec<TaskSlot> {
        let matches =
            |row: &Row| {
                tab.includes(row.file.state)
                    && category.is_none_or(|kind| Category::of(&row.file.path) == kind)
                    && (term.is_empty()
                        || row.file.path.file_name().is_some_and(|name| {
                            name.to_string_lossy().to_lowercase().contains(term)
                        }))
            };
        let slot = |(index, row): (usize, &Row)| TaskSlot {
            id: row.id,
            index,
            rank: 0,
        };
        let mut visible = if category.is_none() && term.is_empty() {
            Vec::with_capacity(count)
        } else {
            Vec::new()
        };
        if tab.includes(State::Waiting) && waiting {
            visible.extend(
                rows.iter()
                    .enumerate()
                    .filter(|(_, r)| r.file.state.active() && matches(r))
                    .map(slot),
            );
            visible.extend(
                rows.iter()
                    .enumerate()
                    .rev()
                    .filter(|(_, r)| r.file.state == State::Waiting)
                    .enumerate()
                    .filter(|(_, (_, r))| matches(r))
                    .map(|(i, entry)| TaskSlot {
                        rank: i + 1,
                        ..slot(entry)
                    }),
            );
            visible.extend(
                rows.iter()
                    .enumerate()
                    .filter(|(_, r)| {
                        !r.file.state.active() && r.file.state != State::Waiting && matches(r)
                    })
                    .map(slot),
            );
        } else {
            visible.extend(
                rows.iter()
                    .enumerate()
                    .filter(|(_, r)| matches(r))
                    .map(slot),
            );
        }
        visible
    }
}

impl Desktop {
    pub(super) fn task_list(
        &mut self,
        view: Rc<TaskIndex>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let term = &view.filter.2;
        let visible = &view.slots;
        let pane = v_flex().flex_1().min_h_0().bg(tone(0xffffff));
        if visible.is_empty() {
            let initial = self.queue.rows.is_empty();
            let title = if initial {
                tr("还没有下载任务", "No downloads yet")
            } else if term.is_empty() {
                if self.category.is_some() {
                    tr("当前筛选下没有任务", "No downloads in this view")
                } else {
                    tr("此分类暂无任务", "No downloads in this category")
                }
            } else {
                tr("未找到匹配的文件", "No matching files")
            };
            return pane.items_center().justify_center().child(
                v_flex()
                    .items_center()
                    .gap(px(13.))
                    .pb(px(30.))
                    .child(
                        icon(if initial { "inbox" } else { "search" }, 38.)
                            .text_color(tone(0x8496ae)),
                    )
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(title),
                    )
                    .when(!term.is_empty() || self.category.is_some(), |s| {
                        s.child(
                            Button::new("clear-filter")
                                .ghost()
                                .icon(icon("rotate-ccw", 14.))
                                .label(tr("清除筛选", "Clear filters"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.show_list(this.tab, None, window, cx)
                                })),
                        )
                    })
                    .when(initial, |s| {
                        s.child(
                            Button::new("paste-link")
                                .icon(icon("clipboard-paste", 16.))
                                .label(if cfg!(target_os = "macos") {
                                    tr("粘贴链接    ⌘V", "Paste URL    Cmd+V")
                                } else {
                                    tr("粘贴链接    Ctrl+V", "Paste URL    Ctrl+V")
                                })
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.paste_link(window, cx)),
                                ),
                        )
                    }),
            );
        }
        let header = if !self.selection.is_empty() {
            self.selection_bar(cx)
        } else {
            h_flex()
                .flex_shrink_0()
                .w_full()
                .px(px(21.))
                .h(px(36.))
                .text_color(tone(SUB))
                .text_size(px(12.))
                .border_b_1()
                .border_color(tone(LINE))
                .bg(tone(0xf9fafc))
                .child(
                    Button::new("select-visible")
                        .small()
                        .ghost()
                        .size(px(26.))
                        .mr(px(9.))
                        .icon(icon("square", 15.))
                        .tooltip(tr("全选 · Ctrl+A", "Select all · Ctrl+A"))
                        .accessibility_label(tr("全选", "Select all"))
                        .on_click(cx.listener(|this, _, w, cx| {
                            this.focus.focus(w, cx);
                            this.select_all_visible(cx)
                        })),
                )
                .child(
                    h_flex()
                        .flex_1()
                        .pr(px(18.))
                        .justify_between()
                        .child(tr("文件名", "File name"))
                        .when(
                            self.tab == Tab::Finished && term.is_empty() && self.category.is_none(),
                            |el| {
                                el.child(
                                    Button::new("clear-completed")
                                        .small()
                                        .ghost()
                                        .icon(icon("trash", 14.))
                                        .label(tr("清除已完成记录", "Clear completed"))
                                        .on_click(cx.listener(|this, _, w, cx| {
                                            this.focus.focus(w, cx);
                                            this.select_all_visible(cx);
                                            this.request_remove_selection(cx);
                                        })),
                                )
                            },
                        ),
                )
                .child(div().w(px(140.)).child(tr("状态", "Status")))
                .child(div().w(px(108.)).child(tr("速度", "Speed")))
                .child(div().w(px(112.)).child(tr("剩余时间", "Time left")))
                .child(div().w(px(74.)).text_center().child(tr("操作", "Actions")))
        };
        let pane = pane.child(header);
        if visible.len() > VIRTUAL_THRESHOLD {
            let viewport = window.use_keyed_state("task-viewport", cx, |_, _| TaskViewport {
                list: ListState::new(0, ListAlignment::Top, px(ROW_HEIGHT * 2.)),
                index: None,
                expanded: None,
                selected: None,
            });
            let state = viewport.update(cx, |viewport, _| {
                viewport.sync(&view, self.selected);
                viewport.list.clone()
            });
            let render = cx.processor(move |this, index: usize, window, cx| {
                let slot = view.slots[index];
                let Some(row) = this
                    .queue
                    .rows
                    .get(slot.index)
                    .filter(|row| row.id == slot.id)
                else {
                    return div().h(px(ROW_HEIGHT)).into_any_element();
                };
                this.row(row, slot.rank, window, cx).into_any_element()
            });
            return pane.child(gpui_kit::list(state, render).w_full().flex_1().min_h_0());
        }
        pane.child(
            v_flex()
                .id("tasks")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .children(
                    visible
                        .iter()
                        .map(|slot| self.row(&self.queue.rows[slot.index], slot.rank, window, cx))
                        .collect::<Vec<_>>(),
                ),
        )
    }
}
