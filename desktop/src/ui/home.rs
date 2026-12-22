//! 首页只显示直链输入、默认设置和至多三条任务；更多操作沿用完整任务列表。
use super::*;
use std::path::Path;

const HOME_TASKS: usize = 3;
// 输入框、任务行与更多入口使用同一列，两个操作按钮在该列右侧。
const INPUT_WIDTH: f32 = 472.;
const BUTTON_SIZE: f32 = 48.;
const BUTTON_GAP: f32 = 12.;

fn needs_preview(address: &str, destination: &Path) -> bool {
    let ext = destination
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    // URL 最后一个路径段为空时，默认文件名 download.bin 的扩展名没有参考意义。
    matches!(ext.as_str(), "" | "php" | "aspx" | "jsp" | "ashx" | "cgi")
        || Url::parse(address).is_ok_and(|url| url.path().ends_with('/'))
}

// 只接受一条完整的 HTTP(S) 网址。手动输入的草稿和刚刚用过的链接不重复填入。
fn clipboard_candidate<'a>(text: &'a str, draft: &str, last: Option<&str>) -> Option<&'a str> {
    let raw = text.trim();
    if (!draft.is_empty() && Some(draft) != last)
        || last == Some(raw)
        || raw.chars().any(char::is_whitespace)
    {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    if !matches!(scheme.to_ascii_lowercase().as_str(), "https" | "http") || rest.starts_with('/') {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    (url.host().is_some() && url.username().is_empty() && url.password().is_none()).then_some(raw)
}

fn visible_tasks(rows: &[Row]) -> impl Iterator<Item = usize> + '_ {
    // 队首是最近添加的任务，派发从队尾开始。首页先留出正在传输的名额。
    let waiting = rows
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, r)| r.file.state == State::Waiting);
    let pending = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| matches!(r.file.state, State::Scheduled | State::Reconnecting));
    rows.iter()
        .enumerate()
        .filter(|(_, r)| r.file.state.active())
        .chain(waiting)
        .chain(pending)
        .chain(
            rows.iter()
                .enumerate()
                .filter(|(_, r)| !Tab::Active.includes(r.file.state)),
        )
        .take(HOME_TASKS)
        .map(|(index, _)| index)
}

impl Desktop {
    pub(super) fn prefill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.queue.preferences.behavior.clipboard {
            return;
        }
        let draft = self.link.read(cx).value();
        let last = self.last_clipboard_link.as_deref();
        if !draft.is_empty() && Some(draft.as_ref()) != last {
            return;
        }
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        let Some(raw) = clipboard_candidate(&text, &draft, last) else {
            return;
        };
        self.last_clipboard_link = Some(raw.to_owned());
        self.link.update(cx, |field, cx| {
            field.set_value(raw.to_owned(), window, cx);
            field.select_all(window, cx);
        });
        self.error = None;
        cx.notify();
    }

    pub(super) fn go_home(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.page = Page::Home;
        // 返回列表时会重置搜索和筛选，首页只保留三条预览所需的下标。
        self.task_index = None;
        self.selection.clear();
        self.settings_hover = false;
        self.error = None;
        self.selected = None;
        self.link.update(cx, |input, cx| input.focus(window, cx));
        self.prefill(window, cx);
        cx.notify();
    }

    pub(super) fn show_list(
        &mut self,
        tab: Tab,
        selected: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.page = Page::List;
        self.selection.clear();
        self.tab = tab;
        self.category = None;
        self.filter_open = false;
        self.selected = selected;
        self.return_to = Page::List;
        self.error = None;
        self.search.update(cx, |s, cx| s.set_value("", window, cx));
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn quick_download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = self.link.read(cx).value();
        let prepared = self.make_file(
            &url,
            "",
            self.queue.folder.clone(),
            self.queue.defaults,
            Schedule::default(),
        );
        // 无文件扩展名的下载接口先展示服务器给出的文件名，避免误存为 download 或脚本名。
        if let Ok(task) = &prepared
            && needs_preview(&task.url, &task.path)
        {
            self.inspect_form(window, cx);
            return;
        }
        match prepared.and_then(|f| self.add_checked(f, false, window, cx)) {
            Ok(None) => return,
            Ok(Some(_)) => {
                self.error = None;
                self.link
                    .update(cx, |input, cx| input.set_value("", window, cx));
            }
            Err(e) => self.error = Some(e.to_string()),
        }
        self.link.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn address_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let typing = !self.link.read(cx).value().trim().is_empty();
        let focused = self.link.read(cx).focus_handle(cx).is_focused(window);
        let gear = motion::transition(
            "gear-hover",
            if self.settings_hover { 0.46_f32 } else { 0. },
            transition(185),
            window,
            cx,
        );
        let accent = if self.error.is_some() {
            RED
        } else if typing {
            BLUE
        } else {
            SUB
        };
        let input = h_flex()
            .w(px(INPUT_WIDTH))
            .h(px(BUTTON_SIZE))
            .px(px(18.))
            .rounded_full()
            .bg(tone(0xffffff))
            .border_1()
            .border_color(tone(if self.error.is_some() {
                0xd88f87
            } else if focused && typing {
                0x75a8ee
            } else if focused {
                0xb8cfea
            } else {
                0xd7dfe9
            }))
            .hover(|s| s.border_color(tone(0x90b5e9)))
            .shadow_sm()
            .gap(px(8.))
            .when(!typing, |el| {
                el.child(icon("link", 18.).text_color(tone(accent)))
            })
            .when(typing, |el| el.child(self.inspect_button(cx)))
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.link)
                        .on_paste({
                            let owner = cx.weak_entity();
                            move |item, w, cx| {
                                let Some(text) = item.text() else {
                                    return false;
                                };
                                if !form::multiple_links(&text) {
                                    return false;
                                }
                                let _ = owner.update(cx, |this, cx| this.paste_batch(text, w, cx));
                                true
                            }
                        })
                        .appearance(false)
                        .bordered(false)
                        .focus_bordered(false)
                        .cleanable(true),
                ),
            );
        let download = primary(Button::new("quick-download"), cx)
            .rounded(px(BUTTON_SIZE / 2.))
            .large()
            .size(px(BUTTON_SIZE))
            .icon(icon("arrow-down-to-line", 22.))
            .tooltip(tr("开始下载  Enter", "Download  Enter"))
            .accessibility_label(tr("开始下载", "Download"))
            .on_click(cx.listener(|this, _, w, cx| this.quick_download(w, cx)));
        let settings = Button::new("defaults")
            .large()
            .size(px(BUTTON_SIZE))
            .rounded(px(BUTTON_SIZE / 2.))
            .icon(
                icon("settings", 21.)
                    .rotate(radians(gear))
                    .text_color(tone(if self.settings_hover { BLUE } else { 0x435268 })),
            )
            .on_hover(cx.listener(|this, hover: &bool, _, cx| {
                this.settings_hover = *hover;
                cx.notify();
            }))
            .tooltip(tr("下载设置", "Settings"))
            .accessibility_label(tr("下载设置", "Settings"))
            .on_click(cx.listener(|this, _, w, cx| this.open_defaults(w, cx)));
        h_flex()
            .gap(px(BUTTON_GAP))
            .child(input)
            .child(download)
            .child(settings)
    }

    fn summary(
        &self,
        row: &Row,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let id = row.id;
        let state = row.file.state;
        let name = row.file.name();
        let (glyph, tint) = list::file_icon(&name);
        let (action, hint) = Self::row_action(state);
        let color = match state {
            State::Running => BLUE,
            State::Complete => GREEN,
            State::Failed => RED,
            _ => SUB,
        };
        let speed = if state == State::Reconnecting {
            list::retry_label(row)
        } else if state == State::Failed
            && let Some(issue) = row.file.issue
        {
            issue.label()
        } else if row.checking {
            let percent = row.checked_bytes.saturating_mul(100) / row.file.saved.max(1);
            local_format!("核对中 {percent}%", "Check {percent}%")
        } else if state == State::Running && row.file.total > 0 && row.received == row.file.total {
            tr("写入中", "Saving").into()
        } else if state == State::Running && !row.rates().is_empty() {
            format!("{}/s", bytes(row.speed as u64))
        } else {
            state.name().to_string()
        };
        // 窄预览保留下载量、剩余量和预计时间。列表中仍按完整的数值和单位显示。
        let compact = |n| bytes(n).replace(' ', "");
        let left = match (state, row.file.total) {
            (State::Complete, _) => "0B".to_string(),
            (_, 0) => tr("未知", "Unknown").to_string(),
            (_, total) => compact(total.saturating_sub(row.received)),
        };
        let mut amounts = local_format!(
            "已下载{}  剩余{}",
            "{} done  {} left",
            compact(row.received),
            left
        );
        if state == State::Complete {
            amounts = bytes(row.file.total);
        } else if row.ready_to_save() {
            amounts = local_format!(
                "{}  ·  继续即可保存",
                "{}  ·  Resume to save",
                bytes(row.file.saved)
            );
        } else if state == State::Failed {
            amounts = row
                .file
                .issue
                .map_or(tr("查看任务详情", "View download details"), |issue| {
                    issue.guidance()
                })
                .into();
        } else if state == State::Scheduled
            && let Some(start) = row.file.schedule.start
        {
            let local = |at| plan::display(at).chars().skip(5).collect::<String>();
            amounts = local_format!("{} 开始", "Start {}", local(start));
            if let Some(stop) = row.file.schedule.stop {
                amounts.push_str(&local_format!("  ·  {} 暂停", "  ·  Pause {}", local(stop)));
            }
        } else if state == State::Reconnecting {
            amounts = if row.file.saved > 0 {
                local_format!(
                    "连接中断 · 已保存 {}",
                    "Offline · {} saved",
                    bytes(row.file.saved)
                )
            } else {
                tr("连接中断", "Connection interrupted").into()
            };
        } else if row.file.segments.1 > 0 {
            amounts = local_format!(
                "已下载 {}    已保存 {}/{} 片",
                "{}    {}/{} segments saved",
                bytes(row.received),
                row.file.segments.0,
                row.file.segments.1
            );
        }
        if let Some(secs) = row.eta_seconds() {
            amounts.push_str(&local_format!(
                "  约{}",
                "  ~{}",
                list::duration_label(secs)
            ));
        }
        let info = v_flex()
            .flex_1()
            .min_w_0()
            .gap(px(4.))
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
                    .child(amounts),
            );
        let rate = v_flex()
            .w(px(94.))
            .items_end()
            .flex_shrink_0()
            .text_size(px(12.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(tone(color))
            .gap(px(2.))
            .child(
                h_flex()
                    .id(("home-status", id))
                    .gap(px(5.))
                    .role(Role::Label)
                    .aria_label(tr("任务状态", "Download status"))
                    .aria_value(speed.clone())
                    .when(state == State::Reconnecting, |s| {
                        s.cursor_pointer()
                            .text_color(tone(BLUE))
                            .hover(|s| s.underline())
                            .role(Role::Button)
                            .aria_label(tr("立即重试", "Retry now"))
                            .tooltip(|w, cx| {
                                component::tooltip::Tooltip::new(tr("立即重试", "Retry now"))
                                    .build(w, cx)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.retry_now(id, cx);
                            }))
                    })
                    .when(state == State::Complete, |s| {
                        s.child(icon("circle-check", 14.))
                    })
                    .child(speed),
            )
            .when(row.rates().len() >= 2 && state.active(), |el| {
                el.child(super::speed::plot(row, 25., color))
            });
        let control = Button::new(("home-action", id))
            .ghost()
            .rounded(px(18.))
            .size(px(32.))
            .icon(icon(action, 17.))
            .tooltip(hint)
            .accessibility_label(hint)
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.operate(id, cx);
            }));
        let value = progress_width(row, window, cx);
        let bar = div()
            .w_full()
            .h(px(3.))
            .rounded_full()
            .bg(tone(0xebf0f6))
            .when(
                row.file.total > 0 || row.file.segments.1 > 0 || state == State::Complete,
                |el| {
                    el.child(
                        div()
                            .h_full()
                            .rounded_full()
                            .bg(tone(color))
                            .w(relative(value)),
                    )
                },
            );
        v_flex()
            .id(("preview", id))
            .w_full()
            .flex_shrink_0()
            .py(px(10.))
            .px(px(14.))
            .rounded(px(12.))
            .border_1()
            .border_color(tone(LINE))
            .bg(tone(0xffffff))
            .hover(|s| s.border_color(tone(0xb8ceed)).bg(tone(0xfcfdff)))
            .cursor_pointer()
            .gap(px(8.))
            .child(
                h_flex()
                    .w_full()
                    .gap(px(10.))
                    .child(icon(glyph, 21.).text_color(tone(tint)))
                    .child(info)
                    .child(rate)
                    .child(control),
            )
            .child(bar)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.show_list(Tab::All, Some(id), window, cx)
            }))
            .with_animation(("new-task", id), reveal(210), |el, t| {
                el.opacity(0.3 + 0.7 * t)
                    .overflow_hidden()
                    .max_h(px(90. * t))
            })
    }

    pub(super) fn home(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        // 仅缓存三条任务的位置。绘制动效时始终取实时进度，无须扫描全部历史。
        if self.home_revision != Some(self.queue.list_revision) {
            self.home_slots.clear();
            self.home_slots.extend(visible_tasks(&self.queue.rows));
            self.home_revision = Some(self.queue.list_revision);
        }
        let tasks = self
            .home_slots
            .iter()
            .map(|&index| self.summary(&self.queue.rows[index], window, cx))
            .collect::<Vec<_>>();
        let empty = tasks.is_empty();
        let mut middle = v_flex()
            .items_start()
            .w(px(INPUT_WIDTH + 2. * (BUTTON_SIZE + BUTTON_GAP)))
            .flex_shrink_0()
            .gap(px(10.))
            .child(self.address_bar(window, cx));
        if let Some(error) = &self.error {
            middle = middle.child(
                h_flex()
                    .w(px(INPUT_WIDTH))
                    .gap(px(8.))
                    .text_size(px(13.))
                    .text_color(tone(RED))
                    .child(div().flex_1().child(error.clone()))
                    .child(
                        Button::new("edit-link")
                            .small()
                            .ghost()
                            .label(tr("编辑任务", "Edit download"))
                            .on_click(cx.listener(|this, _, w, cx| this.open_form(None, w, cx))),
                    ),
            );
        }
        if !empty {
            middle = middle.child(
                v_flex()
                    .w(px(INPUT_WIDTH))
                    .mt(px(10.))
                    .gap(px(9.))
                    .children(tasks),
            );
        }
        middle = middle.child(
            h_flex().w(px(INPUT_WIDTH)).justify_center().child(
                Button::new("show-active")
                    .ghost()
                    .rounded(px(16.))
                    .w(px(58.))
                    .h(px(32.))
                    .icon(icon("ellipsis", 22.).text_color(tone(SUB)))
                    .tooltip(tr("查看下载中任务", "View active downloads"))
                    .accessibility_label(tr("查看下载中任务", "View active downloads"))
                    .on_click(
                        cx.listener(|this, _, w, cx| this.show_list(Tab::Active, None, w, cx)),
                    ),
            ),
        );
        v_flex().flex_1().min_h_0().bg(tone(0xf8fafc)).child(
            v_flex()
                .id("home-scroll")
                .size_full()
                .overflow_y_scroll()
                .items_center()
                .child(div().flex_1().min_h(px(14.)))
                .child(middle)
                .child(div().flex_1().min_h(px(14.)))
                .when(empty, |el| el.child(div().h(px(58.)))),
        )
    }
}
