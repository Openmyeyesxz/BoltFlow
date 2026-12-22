//! 列表多选按稳定任务 ID 记录，范围选择和批量操作仅使用筛选后的显示顺序。
use super::*;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use std::collections::HashSet;

// 提示期间传输继续。确认时按原来的任务 ID 操作，不把新加入的任务算进“全部”。
pub(super) struct PauseRequest {
    targets: HashSet<usize>,
    at_risk: Vec<usize>,
}

// 勾选只在这一次确认中有效，新增或后来完成的任务不能自动获得删除授权。
struct RemovalRequest {
    ids: HashSet<usize>,
    completed: HashSet<usize>,
    delete_files: bool,
}

#[derive(Default)]
pub(super) struct Selection {
    ids: HashSet<usize>,
    anchor: Option<usize>,
    removing: Option<RemovalRequest>,
    actions: Option<SelectionActions>,
}

#[derive(Clone, Copy, Default)]
struct SelectionActions {
    pause: bool,
    resume: bool,
    remove: bool,
}

impl Selection {
    pub(super) fn confirming_removal(&self) -> bool {
        self.removing.is_some()
    }
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }
    pub(super) fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
    pub(super) fn contains(&self, id: usize) -> bool {
        self.ids.contains(&id)
    }
    pub(super) fn retain_visible(&mut self, visible: impl Iterator<Item = usize>) {
        self.actions = None;
        if self.is_empty() {
            return;
        }
        let ids: HashSet<_> = visible.collect();
        self.ids.retain(|id| ids.contains(id));
        if self.anchor.is_some_and(|a| !ids.contains(&a)) {
            self.anchor = None;
        }
        // 确认范围变化后重新选择，不静默缩减已确认的批次。
        if self
            .removing
            .as_ref()
            .is_some_and(|request| !request.ids.is_subset(&self.ids))
        {
            self.removing = None;
        }
    }

    // 选中范围或列表状态变化时才重新判断按钮是否可用，进度动画不影响这些操作。
    fn actions(&mut self, rows: &[Row]) -> SelectionActions {
        *self.actions.get_or_insert_with(|| {
            let mut flags = SelectionActions::default();
            for row in rows.iter().filter(|row| self.ids.contains(&row.id)) {
                let state = row.file.state;
                flags.pause |= Tab::Active.includes(state);
                flags.resume |= matches!(
                    state,
                    State::Paused | State::Pausing | State::Failed | State::Reconnecting
                );
                flags.remove |= state.removable();
            }
            flags
        })
    }

    fn click(
        &mut self,
        visible: &[usize],
        expanded: Option<usize>,
        id: usize,
        range: bool,
        additive: bool,
    ) {
        self.actions = None;
        self.removing = None;
        let anchor = self.anchor.or(expanded).filter(|a| visible.contains(a));
        if range {
            if !additive {
                self.ids.clear();
            }
            let first = anchor.unwrap_or(id);
            let pos = |n| visible.iter().position(|&x| x == n);
            if let (Some(a), Some(b)) = (pos(first), pos(id)) {
                self.ids.extend(&visible[a.min(b)..=a.max(b)]);
                self.anchor = Some(first);
            }
        } else {
            if self.ids.is_empty()
                && let Some(previous) = anchor.filter(|&n| n != id)
            {
                self.ids.insert(previous);
            }
            if !self.ids.insert(id) {
                self.ids.remove(&id);
            }
            self.anchor = (!self.ids.is_empty()).then_some(id);
        }
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Pause,
    Resume,
    Copy,
    Folder,
    Top,
    Remove,
}

#[derive(Clone)]
pub(super) struct DragTask {
    pub(super) id: usize,
    pub(super) name: String,
}

impl Render for DragTask {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .px(px(12.))
            .h(px(38.))
            .gap(px(8.))
            .max_w(px(280.))
            .rounded(px(8.))
            .border_1()
            .border_color(tone(BLUE))
            .bg(tone(0xffffff))
            .text_color(tone(INK))
            .text_size(px(13.))
            .child(icon("grip-vertical", 16.).text_color(tone(BLUE)))
            .child(div().min_w_0().text_ellipsis().child(self.name.clone()))
    }
}

impl Desktop {
    pub(super) fn request_pause_all(&mut self, cx: &mut Context<Self>) {
        self.selection.removing = None;
        // 普通的托盘暂停不需要唤醒主窗口，也不分配整份队列的 ID 集合。
        if !self.queue.rows.iter().any(Row::pause_loses_progress) {
            self.pending_pause = None;
            self.queue.pause_all();
            cx.notify();
            return;
        }
        let ids = self
            .queue
            .rows
            .iter()
            .filter(|row| Tab::Active.includes(row.file.state))
            .map(|row| row.id)
            .collect();
        self.request_pause(ids, cx);
        if self.pending_pause.is_some() {
            self.bring_back(cx);
        }
    }

    pub(super) fn request_pause(&mut self, ids: HashSet<usize>, cx: &mut Context<Self>) {
        self.selection.removing = None;
        self.pause_checked(ids, &[], cx);
    }

    fn pause_checked(
        &mut self,
        targets: HashSet<usize>,
        confirmed: &[usize],
        cx: &mut Context<Self>,
    ) {
        // 等待确认时排队任务可能已开始传输。新出现的重下风险必须由用户确认。
        let at_risk: Vec<_> = self
            .queue
            .rows
            .iter()
            .filter(|row| targets.contains(&row.id) && row.pause_loses_progress())
            .map(|row| row.id)
            .collect();
        if at_risk.iter().any(|id| !confirmed.contains(id)) {
            // 多选可同时包含已完成、失败或已暂停的任务，不要把它们随后的新传输一并暂停。
            let targets = self
                .queue
                .rows
                .iter()
                .filter(|row| Tab::Active.includes(row.file.state) && targets.contains(&row.id))
                .map(|row| row.id)
                .collect();
            self.pending_pause = Some(PauseRequest { targets, at_risk });
        } else {
            self.pending_pause = None;
            for row in &mut self.queue.rows {
                if targets.contains(&row.id) {
                    row.pause();
                }
            }
            self.queue.schedule();
        }
        cx.notify();
    }

    pub(super) fn pause_bar(&self, request: &PauseRequest, cx: &mut Context<Self>) -> Div {
        let count = request.at_risk.len();
        let single = if request.targets.len() == 1 {
            request.at_risk.first().and_then(|&id| self.queue.find(id))
        } else {
            None
        };
        let warning = match single {
            Some(row) if row.file.may_restart => tr(
                "暂停后服务器可能要求从头传输。",
                "The server may restart this download from the beginning.",
            )
            .to_owned(),
            Some(_) => tr(
                "不支持续传，暂停后需从头下载。",
                "Pausing will discard this download’s progress.",
            )
            .to_owned(),
            None if count == 1 => tr(
                "其中 1 个任务暂停后可能需要从头下载。",
                "One download may restart from the beginning.",
            )
            .to_owned(),
            None => local_format!(
                "其中 {count} 个任务暂停后可能需要从头下载。",
                "{count} downloads may restart from the beginning."
            ),
        };
        h_flex()
            .w_full()
            .min_h(px(44.))
            .flex_shrink_0()
            .px(px(18.))
            .py(px(6.))
            .gap(px(10.))
            .bg(tone(SURFACE))
            .border_b_1()
            .border_color(tone(LINE))
            .text_size(px(13.))
            .child(icon("circle-alert", 16.).text_color(tone(RED)))
            .when_some(single, |bar, row| {
                bar.child(
                    div()
                        .min_w_0()
                        .max_w(px(180.))
                        .text_ellipsis()
                        .font_weight(FontWeight::MEDIUM)
                        .child(row.file.name()),
                )
            })
            .child(
                div()
                    .id("pause-warning")
                    .flex_shrink_0()
                    .role(Role::Label)
                    .aria_label(warning.clone())
                    .aria_value(warning.clone())
                    .child(warning),
            )
            .child(div().flex_1())
            .child(
                Button::new("cancel-pause")
                    .small()
                    .ghost()
                    .label(tr("取消", "Cancel"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pending_pause = None;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("confirm-pause")
                    .small()
                    .label(tr("仍要暂停", "Pause anyway"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(request) = this.pending_pause.take() {
                            this.pause_checked(request.targets, &request.at_risk, cx);
                        }
                    })),
            )
    }

    pub(super) fn refresh_pause_warning(&mut self) {
        if let Some(request) = self.pending_pause.as_mut() {
            request
                .at_risk
                .retain(|&id| self.queue.find(id).is_some_and(Row::pause_loses_progress));
            if request.at_risk.is_empty() {
                self.pending_pause = None;
            }
        }
    }

    fn visible_ids(&self, cx: &App) -> Vec<usize> {
        self.visible_rows(cx).map(|row| row.id).collect()
    }
    fn targets(&self, cx: &App) -> Vec<usize> {
        self.visible_rows(cx)
            .map(|row| row.id)
            .filter(|&id| {
                self.selection.contains(id)
                    || (self.selection.is_empty() && self.selected == Some(id))
            })
            .collect()
    }

    pub(super) fn click_row(
        &mut self,
        id: usize,
        event: &ClickEvent,
        checkbox: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.modifiers();
        let additive = modifiers.control || modifiers.platform;
        self.focus.focus(window, cx);
        if !checkbox && !additive && !modifiers.shift {
            self.select(id, cx);
            return;
        }
        let visible = self.visible_ids(cx);
        self.selection.click(
            &visible,
            self.selected.take(),
            id,
            modifiers.shift,
            additive,
        );
        cx.notify();
    }

    pub(super) fn select_all_visible(&mut self, cx: &mut Context<Self>) {
        let ids = self.visible_ids(cx);
        self.selection = Selection {
            anchor: ids.first().copied(),
            ids: ids.into_iter().collect(),
            ..Default::default()
        };
        self.selected = None;
        cx.notify();
    }
    pub(super) fn request_remove_selection(&mut self, cx: &mut Context<Self>) {
        let ids = self.targets(cx);
        self.apply(ids, Operation::Remove, cx);
    }
    pub(super) fn toggle_selection(&mut self, cx: &mut Context<Self>) {
        let ids = self.targets(cx);
        let op = if self.queue.rows.iter().any(|r| {
            (self.selection.contains(r.id)
                || (self.selection.is_empty() && self.selected == Some(r.id)))
                && matches!(
                    r.file.state,
                    State::Running | State::Waiting | State::Reconnecting | State::Scheduled
                )
        }) {
            Operation::Pause
        } else {
            Operation::Resume
        };
        self.apply(ids, op, cx);
    }

    fn apply(&mut self, ids: Vec<usize>, op: Operation, cx: &mut Context<Self>) {
        let Some(&first) = ids.first() else {
            return;
        };
        self.selection.removing = None;
        match op {
            Operation::Pause => {
                self.request_pause(ids.into_iter().collect(), cx);
                return;
            }
            Operation::Resume => {
                self.pending_pause = None;
                let selected: HashSet<_> = ids.into_iter().collect();
                for row in self
                    .queue
                    .rows
                    .iter_mut()
                    .filter(|r| selected.contains(&r.id))
                {
                    row.resume();
                }
                self.queue.schedule();
            }
            Operation::Copy => {
                let selected: HashSet<_> = ids.into_iter().collect();
                let links = self
                    .visible_rows(cx)
                    .filter(|row| selected.contains(&row.id))
                    .map(|row| row.file.url.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if !links.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(links));
                    self.confirm(tr("已复制链接", "Links copied"), cx);
                }
            }
            Operation::Folder => {
                if let Some(row) = self.queue.find(first) {
                    if row.file.path.is_file() {
                        cx.reveal_path(&row.file.path);
                    } else if let Some(folder) = row.file.path.parent().filter(|p| p.is_dir()) {
                        cx.open_with_system(folder);
                    } else {
                        self.queue.notice =
                            Some(tr("下载目录暂时不可用", "Download folder unavailable").into());
                    }
                }
            }
            Operation::Top => {
                self.queue.reorder_waiting(first, None);
            }
            Operation::Remove => {
                if let Err(err) = self.ensure_removal_ready() {
                    self.confirm(err.to_string(), cx);
                    return;
                }
                self.pending_pause = None;
                let selected: HashSet<_> = ids.into_iter().collect();
                let removable_ids: HashSet<_> = self
                    .queue
                    .rows
                    .iter()
                    .filter(|r| selected.contains(&r.id) && r.file.state.removable())
                    .map(|r| r.id)
                    .collect();
                if removable_ids.is_empty() {
                    return;
                }
                self.selected = None;
                self.selection.ids = selected;
                self.selection.actions = None;
                self.selection.anchor = Some(first);
                let completed = self
                    .queue
                    .rows
                    .iter()
                    .filter(|r| removable_ids.contains(&r.id) && r.file.state == State::Complete)
                    .map(|r| r.id)
                    .collect();
                self.selection.removing = Some(RemovalRequest {
                    ids: removable_ids,
                    completed,
                    delete_files: false,
                });
            }
        }
        cx.notify();
    }

    pub(super) fn ensure_removal_ready(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.checking_removal,
            tr("正在核对上次选择的文件", "Checking the previous selection")
        );
        Ok(())
    }

    fn remove_confirmed(&mut self, cx: &mut Context<Self>) {
        let Some(request) = self.selection.removing.take() else {
            return;
        };
        if request.delete_files {
            let check = self.queue.check_batch(request.ids, request.completed);
            self.checking_removal = true;
            self.confirm(tr("正在核对文件", "Checking files"), cx);
            cx.notify();
            cx.spawn(async move |view, cx| {
                let checked = check.await.map_err(anyhow::Error::from).and_then(|r| r);
                let _ = view.update(cx, |this, cx| {
                    this.checking_removal = false;
                    let result = checked.and_then(|plan| this.queue.commit_removal(plan));
                    this.complete_removal(result, cx);
                });
            })
            .detach();
            return;
        }
        let result = self.queue.remove_records(request.ids);
        self.complete_removal(result, cx);
    }

    fn complete_removal(&mut self, result: anyhow::Result<usize>, cx: &mut Context<Self>) {
        match result {
            Ok(count) => {
                self.selection.clear();
                self.confirm_removal(count, cx);
            }
            Err(err) => self.queue.notice = Some(err.to_string()),
        }
        cx.notify();
    }

    pub(super) fn removal_action(checked: bool) -> &'static str {
        if checked {
            tr("移除并删除", "Remove and delete")
        } else {
            tr("移除", "Remove")
        }
    }

    pub(super) fn local_file_choice(&self, checked: bool, cx: &mut Context<Self>) -> Checkbox {
        let label = tr("同时删除本地文件", "Also delete local files");
        Checkbox::new("delete-local-files")
            .label(label)
            .accessibility_label(label)
            .checked(checked)
            .flex_shrink_0()
            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                if let Page::Forget { delete_file, .. } = &mut this.page {
                    *delete_file = *checked;
                } else if let Some(request) = &mut this.selection.removing {
                    request.delete_files = *checked;
                }
                cx.notify();
            }))
    }

    pub(super) fn selection_bar(&mut self, cx: &mut Context<Self>) -> Div {
        let n = self.selection.ids.len();
        let bar = h_flex()
            .flex_shrink_0()
            .px(px(18.))
            .w_full()
            .gap(px(7.))
            .h(px(43.))
            .border_b_1()
            .border_color(tone(LINE))
            .bg(tone(SURFACE))
            .text_color(tone(INK))
            .text_size(px(13.));
        if let Some(request) = &self.selection.removing {
            let count = request.ids.len();
            let finished = request.completed.len();
            let partial = count - finished;
            let checked = request.delete_files;
            let message = match (partial, checked) {
                (0, false) if count == 1 => tr(
                    "移除这条记录，保留文件？",
                    "Remove this entry and keep the file?",
                )
                .into(),
                (0, false) => local_format!(
                    "移除 {count} 条记录，保留文件？",
                    "Remove {count} entries and keep the files?"
                ),
                (0, true) if count == 1 => tr(
                    "撤销期结束后永久删除此文件",
                    "Permanently delete this file after undo expires",
                )
                .into(),
                (0, true) => local_format!(
                    "撤销期结束后永久删除 {finished} 个文件",
                    "Permanently delete {finished} files after undo expires"
                ),
                (_, true) => local_format!(
                    "清理 {partial} 项断点，永久删除 {finished} 个文件",
                    "Discard partial downloads and permanently delete files ({finished})"
                ),
                (_, false) => local_format!(
                    "移除 {count} 项，清理 {partial} 项断点",
                    "Remove selected entries ({count}) and discard partial downloads"
                ),
            };
            return bar
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(tone(if checked { RED } else { INK }))
                        .child(message),
                )
                .when(finished > 0, |bar| {
                    bar.child(self.local_file_choice(checked, cx))
                })
                .child(
                    Button::new("cancel-remove")
                        .small()
                        .ghost()
                        .label(tr("取消", "Cancel"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.selection.removing = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("confirm-remove")
                        .small()
                        .danger()
                        .label(Self::removal_action(checked))
                        .on_click(cx.listener(|this, _, _, cx| this.remove_confirmed(cx))),
                );
        }
        let actions = self.selection.actions(&self.queue.rows);
        let mut bar = bar
            .child(
                Button::new("clear-selection")
                    .small()
                    .ghost()
                    .icon(icon("x", 15.))
                    .tooltip(tr("取消选择", "Clear selection"))
                    .accessibility_label(tr("取消选择", "Clear selection"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.selection.clear();
                        cx.notify();
                    })),
            )
            .child(local_format!("已选 {n} 项", "Selected · {n}"))
            .child(div().flex_1());
        for (i, (glyph, label, op, enabled)) in [
            (
                "pause",
                tr("暂停", "Pause"),
                Operation::Pause,
                actions.pause,
            ),
            (
                "play",
                tr("继续下载", "Resume"),
                Operation::Resume,
                actions.resume,
            ),
            ("copy", tr("复制链接", "Copy links"), Operation::Copy, true),
            (
                "trash",
                tr("移除任务", "Remove"),
                Operation::Remove,
                actions.remove,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            bar = bar.child(
                Button::new(("bulk", i))
                    .small()
                    .ghost()
                    .icon(icon(glyph, 15.))
                    .label(label)
                    .disabled(!enabled)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.apply(this.targets(cx), op, cx)),
                    ),
            );
        }
        bar
    }

    pub(super) fn row_menu(
        &self,
        mut menu: PopupMenu,
        id: usize,
        owner: WeakEntity<Self>,
        cx: &App,
    ) -> PopupMenu {
        let Some(row) = self.queue.find(id) else {
            return menu;
        };
        let multi = self.selection.contains(id) && self.selection.ids.len() > 1;
        let ids = if multi { self.targets(cx) } else { vec![id] };
        let states = || {
            self.queue
                .rows
                .iter()
                .filter(|r| {
                    if multi {
                        self.selection.contains(r.id)
                    } else {
                        r.id == id
                    }
                })
                .map(|r| r.file.state)
        };
        let item = |title: &'static str, glyph: &'static str, op: Operation| {
            let owner = owner.clone();
            let ids = ids.clone();
            PopupMenuItem::new(title)
                .icon(icon(glyph, 15.))
                .on_click(move |_, _, cx| {
                    let _ = owner.update(cx, |this, cx| this.apply(ids.clone(), op, cx));
                })
        };
        if states().any(|s| {
            matches!(
                s,
                State::Running | State::Waiting | State::Reconnecting | State::Scheduled
            )
        }) {
            menu = menu.item(item(tr("暂停", "Pause"), "pause", Operation::Pause));
        }
        if states().any(|s| {
            matches!(
                s,
                State::Paused | State::Failed | State::Pausing | State::Reconnecting
            )
        }) {
            menu = menu.item(item(tr("继续下载", "Resume"), "play", Operation::Resume));
        }
        if !multi && row.file.state == State::Waiting {
            menu = menu.item(item(
                tr("置顶", "Move to front"),
                "arrow-up-to-line",
                Operation::Top,
            ));
        }
        menu = menu.item(item(tr("复制链接", "Copy links"), "copy", Operation::Copy));
        if !multi {
            menu = menu.item(item(
                tr("打开文件夹", "Open folder"),
                "folder-open",
                Operation::Folder,
            ));
        }
        if states().any(State::removable) {
            menu = menu.separator().item(item(
                tr("移除任务", "Remove download"),
                "trash",
                Operation::Remove,
            ));
        }
        menu
    }
}
