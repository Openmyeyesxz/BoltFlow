//! 首页快速下载与完整列表共用一个任务队列，快捷输入和高级表单独立保存草稿。
#[cfg(windows)]
mod drop_links;
mod form;
mod home;
mod inspect;
mod jobs;
mod list;
mod options;
pub(crate) mod platform;
mod selection;
mod settings;
use settings::{InputKind, SystemDraft};
mod speed;
mod welcome;
use self::platform::tone;
use crate::{
    plan::{self, Schedule},
    queue::{AfterDownload, Appearance, Behavior},
};
use boltflow::local_format;
use boltflow::locale::tr;
pub(crate) use welcome::Welcome;

use crate::queue::{Defaults, FileTask, Queue, Row, State, suggested_name};
use crate::{files::Category, queue::Preferences};
use gpui_kit::base::motion::{self, MotionReveal, Transition};
use gpui_kit::{
    component::{
        Disableable, Icon, Sizable, TitleBar,
        button::{Button, ButtonCustomVariant, ButtonVariants},
        h_flex,
        input::{Input, InputEvent, InputState, Textarea, TextareaState},
        v_flex,
    },
    prelude::*,
    *,
};
use options::ProxyMode;
use std::{path::PathBuf, time::Duration};
use url::Url;

const BG: u32 = 0xf4f7fa;
const INK: u32 = 0x1b2636;
const SUB: u32 = 0x586679;
const LINE: u32 = 0xe2e7ee;
const BLUE: u32 = 0x1664cb;
const RED: u32 = 0xb24036;
const GREEN: u32 = 0x147862;
const TINT: u32 = 0xeaf2ff;
const SURFACE: u32 = 0xf6f8fb;

fn reveal(ms: u64) -> Animation {
    Animation::new(Duration::from_millis(ms)).with_easing(|t| 1. - (1. - t).powi(3))
}

fn transition(ms: u64) -> Transition {
    Transition::new(Duration::from_millis(ms))
}

// 只为可见任务按实际到达的进度插值。校验和暂停时立即显示真实值。
fn progress_width(row: &Row, window: &mut Window, cx: &mut App) -> f32 {
    let target = row.fraction();
    if row.file.state != State::Running || row.checking {
        return target;
    }
    let value = motion::transition((row.id, "received"), target, transition(210), window, cx);
    value.min(target)
}

fn icon(name: &'static str, side: f32) -> Icon {
    Icon::empty()
        .path(format!("icons/{name}.svg"))
        .size(px(side))
}

fn app_mark(round: bool, side: f32) -> impl IntoElement {
    use std::sync::{Arc, OnceLock};
    static TITLE: OnceLock<Arc<Image>> = OnceLock::new();
    static CAPSULE: OnceLock<Arc<Image>> = OnceLock::new();
    let (cache, data): (_, &[u8]) = if round {
        (&CAPSULE, include_bytes!("../../assets/capsule.png"))
    } else {
        (&TITLE, include_bytes!("../../assets/title.png"))
    };
    let mark = cache.get_or_init(|| Arc::new(Image::from_bytes(ImageFormat::Png, data.to_vec())));
    img(mark.clone()).size(px(side)).flex_shrink_0()
}

fn primary(button: Button, cx: &App) -> Button {
    let colors = ButtonCustomVariant::new(cx)
        .color(rgb(BLUE).into())
        .foreground(rgb(0xffffff).into())
        .hover(rgb(0x1255ad).into())
        .active(rgb(0x104b99).into());
    button.custom(colors).bg(rgb(BLUE))
}

fn bytes(n: u64) -> String {
    let mut value = n as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB"] {
        if value < 1024. || unit == "TiB" {
            return if unit == "B" || value >= 100. {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.;
    }
    unreachable!()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    All,
    Active,
    Paused,
    Finished,
    Failed,
}
impl Tab {
    fn of(state: State) -> Self {
        match state {
            State::Complete => Self::Finished,
            State::Paused => Self::Paused,
            State::Failed => Self::Failed,
            State::Running
            | State::Pausing
            | State::Waiting
            | State::Scheduled
            | State::Reconnecting => Self::Active,
        }
    }

    fn includes(self, state: State) -> bool {
        self == Self::All || self == Self::of(state)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Home,
    List,
    Defaults,
    New,
    Batch,
    Plan(usize),
    Adjust(usize),
    Renew(usize),
    Log(usize),
    Forget { id: usize, delete_file: bool },
}

pub struct Desktop {
    queue: Queue,
    task_index: Option<std::rc::Rc<list::TaskIndex>>,
    home_revision: Option<u64>,
    home_slots: Vec<usize>,
    tab: Tab,
    page: Page,
    return_to: Page,
    selected: Option<usize>,
    selection: selection::Selection,
    pending_pause: Option<selection::PauseRequest>,
    checking_removal: bool,
    quitting: bool,
    window_state: platform::WindowState,
    inspection: inspect::Inspection,
    #[cfg(windows)]
    login: Result<(bool, bool), String>,
    link: Entity<InputState>,
    last_clipboard_link: Option<String>,
    search: Entity<InputState>,
    url: Entity<InputState>,
    name: Entity<InputState>,
    speed: Entity<InputState>,
    limit_timer: Option<Task<()>>,
    user_agent: Entity<InputState>,
    proxy: Entity<InputState>,
    global_limit: Entity<InputState>,
    batch: Entity<TextareaState>,
    single_draft: Option<jobs::SingleDraft>,
    start_at: Entity<InputState>,
    stop_at: Entity<InputState>,
    behavior: Behavior,
    tray: crate::tray::Tray,
    main: AnyWindowHandle,
    monitor: Option<AnyWindowHandle>,
    opening_float: bool,
    proxy_mode: ProxyMode,
    feedback: Option<String>,
    undo_timer: Option<Task<()>>,
    system: SystemDraft,
    feedback_timer: Option<Task<()>>,
    settings_hover: bool,
    folders: bool,
    settings_index: usize,
    filter_open: bool,
    category: Option<Category>,
    folder: PathBuf,
    connections: usize,
    ramp: bool,
    advanced: bool,
    error: Option<String>,
    focus: FocusHandle,
}

impl Desktop {
    pub fn new(queue: Queue, window: &mut Window, cx: &mut Context<Self>) -> Self {
        #[cfg(windows)]
        drop_links::attach(window);
        let mut input = || cx.new(|cx| InputState::new(window, cx));
        let link = input();
        let search = input();
        let url = input();
        let name = input();
        let speed = input();
        let user_agent = input();
        let proxy = input();
        let global_limit = input();
        let start_at = input();
        let stop_at = input();
        let batch = cx.new(|cx| TextareaState::new(window, cx).rows(5));
        cx.subscribe(&batch, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.error = None;
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&name, |this, _, event: &InputEvent, cx| {
            if this.page == Page::New && matches!(event, InputEvent::Change) {
                this.inspection.conflict = None;
                cx.notify();
            }
        })
        .detach();
        for (field, kind) in [
            (&speed, InputKind::Speed),
            (&global_limit, InputKind::Global),
            (&proxy, InputKind::Proxy),
            (&user_agent, InputKind::UserAgent),
        ] {
            cx.subscribe_in(
                field,
                window,
                move |this, _, event: &InputEvent, w, cx| match event {
                    InputEvent::Change if this.page == Page::New => {
                        this.error = None;
                        cx.notify();
                    }
                    InputEvent::Change if kind.is_limit() => this.edit_limit(kind, cx),
                    InputEvent::Change => this.apply_input(kind, cx),
                    InputEvent::Blur | InputEvent::PressEnter { .. } if kind.is_limit() => {
                        this.flush_limit(w, cx);
                    }
                    _ => {}
                },
            )
            .detach();
        }
        cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.selected = None;
                this.selection.clear();
                cx.notify();
            }
        })
        .detach();
        cx.subscribe_in(&url, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::Change) {
                match this.page {
                    Page::New => this.check_preview_url(window, cx),
                    Page::Renew(_) if this.error.is_some() => {
                        this.error = None;
                        cx.notify();
                    }
                    _ => {}
                }
            }
        })
        .detach();
        cx.subscribe_in(&link, window, |this, _, event: &InputEvent, window, cx| {
            if this.page == Page::Home {
                match event {
                    InputEvent::PressEnter { .. } => this.quick_download(window, cx),
                    InputEvent::Change => {
                        this.error = None;
                        cx.notify();
                    }
                    InputEvent::Focus | InputEvent::Blur => cx.notify(),
                }
            }
        })
        .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && this.page == Page::Home {
                this.prefill(window, cx);
            } else if !window.is_window_active() {
                this.flush_limit(window, cx);
            }
        })
        .detach();
        for field in [
            &url,
            &name,
            &speed,
            &user_agent,
            &proxy,
            &global_limit,
            &start_at,
            &stop_at,
        ] {
            cx.subscribe_in(field, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    if matches!(this.page, Page::Defaults | Page::Adjust(_)) {
                        this.focus.focus(window, cx);
                    } else {
                        this.submit(window, cx);
                    }
                }
            })
            .detach();
        }
        // 任务、托盘和拖放事件能立即唤醒界面。无传输、计划或待办时不创建计时器。
        let signal = queue.wake.clone();
        let tray = crate::tray::Tray::new(window, &signal);
        // 主窗口可能先于退出回调销毁，保留队列到真正退出时再收尾。
        let desktop = cx.entity();
        App::on_app_quit(cx, move |app| {
            let (quitting, finish) =
                desktop.update(app, |this, _| (this.quitting, this.queue.shutdown()));
            async move {
                // 主动退出时主线程在图形资源释放后汇合。系统关机仍使用 GPUI 提供的等待期。
                if !quitting {
                    finish.await;
                }
            }
        })
        .detach();
        cx.spawn(async move |view, cx| {
            loop {
                let Ok(delay) = view.update(cx, |this, cx| {
                    this.tick(cx);
                    this.next_tick()
                }) else {
                    break;
                };
                if let Some(after) = delay {
                    tokio::select! {
                        _ = signal.notified() => (),
                        _ = cx.background_executor().timer(after) => (),
                    }
                } else {
                    signal.notified().await;
                }
                #[cfg(windows)]
                while let Some(text) = drop_links::take() {
                    let Ok(main) = view.read_with(cx, |this, _| this.main) else {
                        break;
                    };
                    let _ = main.update(cx, |_, w, cx| {
                        let _ = view.update(cx, |this, cx| this.receive_links(text, w, cx));
                    });
                }
            }
        })
        .detach();
        let focus = cx.focus_handle();
        let behavior = queue.preferences.behavior;
        let main = window.window_handle();
        let owner = cx.weak_entity();
        cx.on_window_closed(move |cx, closed| {
            if main.window_id() == closed {
                let _ = owner.update(cx, |this, _| this.quitting = true);
                cx.quit();
                return;
            }
            // 自动隐藏由 Desktop 自己发起。等本轮更新结束，再区分自动隐藏和手动关闭。
            let owner = owner.clone();
            cx.defer(move |cx| {
                let _ = owner.update(cx, |this, cx| {
                    if this.monitor.is_some_and(|w| w.window_id() == closed) {
                        this.forget_float(cx);
                    }
                });
            });
        })
        .detach();
        cx.observe_window_appearance(window, |this, _, cx| {
            let theme = if this.page == Page::Defaults {
                this.behavior.theme
            } else {
                this.queue.preferences.behavior.theme
            };
            if theme == Appearance::System {
                platform::set_theme(theme, cx);
            }
        })
        .detach();
        let folder = queue.folder.clone();
        let mut desktop = Self {
            queue,
            task_index: None,
            home_revision: None,
            home_slots: Vec::new(),
            tab: Tab::All,
            page: Page::Home,
            return_to: Page::Home,
            link,
            last_clipboard_link: None,
            selected: None,
            selection: Default::default(),
            pending_pause: None,
            checking_removal: false,
            quitting: false,
            window_state: Default::default(),
            inspection: Default::default(),
            #[cfg(windows)]
            login: Ok((false, false)),
            search,
            url,
            name,
            speed,
            limit_timer: None,
            user_agent,
            proxy,
            proxy_mode: ProxyMode::System,
            feedback: None,
            undo_timer: None,
            system: behavior.into(),
            feedback_timer: None,
            settings_hover: false,
            folders: false,
            settings_index: 0,
            tray,
            main,
            monitor: None,
            opening_float: false,
            behavior,
            batch,
            single_draft: None,
            global_limit,
            start_at,
            stop_at,
            filter_open: false,
            category: None,
            folder,
            connections: boltflow::DEFAULT_CONNECTIONS,
            ramp: false,
            advanced: false,
            error: None,
            focus,
        };
        desktop.localize(window, cx);
        desktop.go_home(window, cx);
        desktop.observe_bounds(window, cx);
        desktop.sync_windows(cx);
        desktop
    }

    fn localize(&self, window: &mut Window, cx: &mut Context<Self>) {
        for (input, hint) in [
            (&self.link, tr("粘贴下载链接", "Paste a download link")),
            (&self.search, tr("搜索文件", "Search files")),
            (
                &self.url,
                tr("粘贴 HTTP 或 HTTPS 下载链接", "Paste an HTTP or HTTPS link"),
            ),
            (&self.name, tr("自动识别文件名", "Use file name from URL")),
            (&self.speed, tr("不限速", "Unlimited")),
            (
                &self.user_agent,
                tr("留空使用默认标识", "Leave blank for the default"),
            ),
            (
                &self.proxy,
                tr(
                    "例如 http://proxy.example:8080",
                    "e.g. http://proxy.example:8080",
                ),
            ),
            (&self.global_limit, tr("不限速", "Unlimited")),
            (&self.start_at, tr("立即开始", "Start now")),
            (&self.stop_at, tr("不自动暂停", "No stop time")),
        ] {
            input.update(cx, |state, cx| state.set_placeholder(hint, window, cx));
        }
        self.batch.update(cx, |state, cx| {
            state.set_placeholder(
                tr(
                    "每行一个 HTTP(S) 或 M3U8 链接",
                    "One HTTP(S) or M3U8 link per line",
                ),
                window,
                cx,
            )
        });
    }

    fn confirm_removal(&mut self, count: usize, cx: &mut Context<Self>) {
        self.feedback_timer = None;
        let files = self.queue.pending_local_files();
        self.feedback = Some(if files == 1 {
            tr(
                "已移除 · 8 秒内撤销可保留文件",
                "Removed · Undo within 8s to keep the file",
            )
            .into()
        } else if files > 1 {
            local_format!(
                "已移除 {count} 项 · 8 秒内撤销可保留 {files} 个文件",
                "Removed {count} · Undo within 8s to keep {files} files"
            )
        } else if count == 1 {
            tr(
                "已移除 1 项 · 8 秒内可撤销",
                "Removed 1 item · Undo within 8s",
            )
            .into()
        } else {
            local_format!(
                "已移除 {count} 项 · 8 秒内可撤销",
                "Removed {count} items · Undo within 8s"
            )
        });
        self.undo_timer = Some(cx.spawn(async move |view, cx| {
            cx.background_executor().timer(Duration::from_secs(8)).await;
            let _ = view.update(cx, |this, cx| {
                this.feedback = None;
                this.queue.clear_undo();
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn undo_removal(&mut self, cx: &mut Context<Self>) {
        match self.queue.undo_remove() {
            Ok(n) => {
                self.undo_timer = None;
                self.confirm(
                    local_format!("已恢复 {n} 条记录", "Restored {n} entries"),
                    cx,
                );
            }
            Err(e) => {
                self.queue.notice = Some(e.to_string());
                cx.notify();
            }
        }
    }

    fn confirm(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        if self.queue.can_undo_remove() {
            return;
        }
        self.feedback = Some(message.into());
        self.feedback_timer = Some(cx.spawn(async move |view, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1650))
                .await;
            let _ = view.update(cx, |this, cx| {
                this.feedback = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn toolbar(&self, index: &list::TaskIndex, cx: &mut Context<Self>) -> impl IntoElement {
        let mut tabs = h_flex().gap(px(16.)).h_full();
        for (idx, (tab, label)) in [
            (Tab::All, tr("全部", "All")),
            (Tab::Active, tr("下载中", "Active")),
            (Tab::Paused, tr("已暂停", "Paused")),
            (Tab::Finished, tr("已完成", "Done")),
            (Tab::Failed, tr("失败", "Failed")),
        ]
        .into_iter()
        .enumerate()
        {
            let active = self.tab == tab;
            let n = index.count(tab);
            if tab == Tab::Failed && n == 0 && !active {
                continue;
            }
            tabs = tabs.child(
                h_flex()
                    .id(("tab", idx))
                    .aria_label(label)
                    .role(Role::Button)
                    .h_full()
                    .gap(px(5.))
                    .cursor_pointer()
                    .text_color(tone(if active { INK } else { SUB }))
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .relative()
                    .hover(|s| s.text_color(tone(BLUE)))
                    .child(label)
                    .when(n > 0, |el| {
                        el.child(
                            div()
                                .text_size(px(12.))
                                .text_color(tone(SUB))
                                .child(n.to_string()),
                        )
                    })
                    .when(active, |el| {
                        el.child(
                            div()
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .right_0()
                                .h(px(3.))
                                .rounded_full()
                                .bg(rgb(BLUE)),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.tab = tab;
                        this.selected = None;
                        this.selection.clear();
                        cx.notify();
                    })),
            );
        }
        h_flex()
            .px(px(22.))
            .h(px(58.))
            .flex_shrink_0()
            .gap(px(12.))
            .border_b_1()
            .border_color(tone(LINE))
            .child(
                Button::new("back-home")
                    .ghost()
                    .small()
                    .icon(icon("arrow-left", 17.))
                    .tooltip(tr("返回首页", "Home"))
                    .accessibility_label(tr("返回首页", "Home"))
                    .on_click(cx.listener(|this, _, window, cx| this.go_home(window, cx))),
            )
            .child(tabs)
            .child(div().flex_1())
            .child(
                Button::new("batch")
                    .small()
                    .ghost()
                    .icon(icon("list-plus", 17.))
                    .tooltip(tr("批量下载  Ctrl+B", "Batch download  Ctrl+B"))
                    .accessibility_label(tr("批量下载", "Batch download"))
                    .on_click(cx.listener(|this, _, w, cx| this.open_batch(w, cx))),
            )
            .child(
                Button::new("filter")
                    .ghost()
                    .small()
                    .icon(icon("list-filter", 17.))
                    .tooltip(tr("按类型筛选", "Filter by type"))
                    .accessibility_label(tr("按类型筛选", "Filter by type"))
                    .when(self.filter_open, |b| b.bg(tone(0xe0ebf9)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.filter_open = !this.filter_open;
                        if !this.filter_open {
                            this.category = None
                        }
                        cx.notify();
                    })),
            )
            .child(
                div().w(px(160.)).child(
                    Input::new(&self.search)
                        .prefix(icon("search", 15.))
                        .cleanable(true),
                ),
            )
            .child(
                primary(Button::new("new"), cx)
                    .icon(icon("plus", 16.))
                    .label(tr("新建下载", "New download"))
                    .on_click(cx.listener(|this, _, window, cx| this.open_form(None, window, cx))),
            )
    }

    fn open_download_folder(&mut self, cx: &mut Context<Self>) {
        let dir = &self.queue.folder;
        if dir.is_dir() {
            cx.open_with_system(dir);
        } else {
            self.queue.notice =
                Some(tr("下载目录暂时不可用", "Download folder unavailable").into());
            cx.notify();
        }
    }

    fn footer(&self, index: &list::TaskIndex, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .h(px(39.))
            .px(px(18.))
            .gap(px(8.))
            .flex_shrink_0()
            .border_t_1()
            .border_color(tone(LINE))
            .text_size(px(12.))
            .text_color(tone(SUB))
            .child(icon("arrow-down", 14.))
            .child(if let Some(speed) = index.total_speed(&self.queue.rows) {
                format!("{}/s", bytes(speed as u64))
            } else {
                tr("空闲", "Idle").to_owned()
            })
            .child(div().ml(px(6.)).child(local_format!(
                "共 {} 个任务",
                "Total · {}",
                self.queue.rows.len()
            )))
            .child(div().flex_1())
            .child(
                Button::new("reveal-dir")
                    .ghost()
                    .small()
                    .icon(icon("folder-open", 15.))
                    .label(tr("下载文件夹", "Downloads folder"))
                    .on_click(cx.listener(|this, _, _, cx| this.open_download_folder(cx))),
            )
    }
}

pub(crate) fn set_language(english: bool) {
    boltflow::locale::set_english(english);
    component::set_locale(if english { "en" } else { "zh-CN" });
}

pub(crate) fn desktop(mut queue: Queue, window: &mut Window, cx: &mut App) -> Entity<Desktop> {
    set_language(queue.preferences.behavior.english);
    platform::set_theme(queue.preferences.behavior.theme, cx);
    queue.start_maintenance();
    cx.new(|cx| Desktop::new(queue, window, cx))
}

fn shell(cx: &App) -> Div {
    let head = TitleBar::new().bg(tone(BG)).child(
        h_flex()
            .gap(px(9.))
            .pl(px(4.))
            .child(app_mark(false, 20.))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(14.))
                    .child("BoltFlow"),
            ),
    );
    v_flex()
        .font(platform::ui_font(cx))
        .size_full()
        .relative()
        .text_size(px(14.))
        .text_color(tone(INK))
        .bg(tone(BG))
        .child(head)
}

impl Render for Desktop {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut shell = shell(cx).track_focus(&self.focus).on_key_down(cx.listener(
            |this, event: &KeyDownEvent, window, cx| {
                let key = &event.keystroke;
                if key.key == "escape" && this.pending_pause.take().is_some() {
                    cx.notify();
                    return;
                }
                if this.page == Page::List
                    && !this.selection.confirming_removal()
                    && !this.search.read(cx).focus_handle(cx).is_focused(window)
                {
                    match key.key.as_str() {
                        "a" if key.modifiers.control || key.modifiers.platform => {
                            this.select_all_visible(cx);
                            return;
                        }
                        "delete" => {
                            this.request_remove_selection(cx);
                            return;
                        }
                        "space" => {
                            this.toggle_selection(cx);
                            return;
                        }
                        _ => {}
                    }
                }
                if key.key == "escape" {
                    match this.page {
                        Page::Home => {
                            this.error = None;
                            this.focus.focus(window, cx);
                            cx.notify();
                        }
                        Page::List if !this.selection.is_empty() => {
                            this.selection.clear();
                            cx.notify();
                        }
                        Page::List if this.selected.is_some() => {
                            this.selected = None;
                            cx.notify();
                        }
                        Page::List => this.go_home(window, cx),
                        _ => this.cancel(window, cx),
                    }
                } else if key.modifiers.control || key.modifiers.platform {
                    if key.key == "b" && matches!(this.page, Page::List | Page::Home) {
                        this.open_batch(window, cx);
                        return;
                    }
                    if key.key == "n" && matches!(this.page, Page::Home | Page::List) {
                        this.open_form(None, window, cx);
                    }
                    if key.key == "v" && this.page == Page::List && this.focus.is_focused(window) {
                        this.paste_link(window, cx);
                    }
                    if key.key == "f" && matches!(this.page, Page::Home | Page::List) {
                        if this.page == Page::Home {
                            this.show_list(Tab::All, None, window, cx);
                        }
                        this.search.update(cx, |s, cx| s.focus(window, cx));
                    }
                }
            },
        ));
        if let Some(request) = &self.pending_pause {
            shell = shell.child(self.pause_bar(request, cx));
        }
        if let Some(message) = self.queue.current_notice() {
            shell = shell.child(
                h_flex()
                    .px(px(22.))
                    .gap(px(8.))
                    .text_color(tone(RED))
                    .child(message)
                    .child(
                        Button::new("dismiss")
                            .small()
                            .ghost()
                            .icon(icon("x", 14.))
                            .tooltip(tr("关闭", "Close"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.queue.dismiss_notice();
                                cx.notify();
                            })),
                    ),
            );
        }
        let shell = match self.page {
            Page::Home => shell.child(self.home(window, cx)),
            Page::List => {
                let index = self.prepare_list(cx);
                shell
                    .child(self.toolbar(&index, cx))
                    .when(self.filter_open, |s| {
                        s.child(self.categories(cx).overflow_hidden().with_animation(
                            "types",
                            reveal(160),
                            |el, t| el.h(px(40. * t)).opacity(t),
                        ))
                    })
                    .child(self.task_list(index.clone(), window, cx))
                    .child(self.footer(&index, cx))
            }
            _ => return shell.child(self.form(window, cx)),
        };
        shell.when_some(self.feedback.clone(), |s, message| {
            s.child(
                h_flex()
                    .absolute()
                    .bottom(px(50.))
                    .left_0()
                    .right_0()
                    .justify_center()
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .bg(rgb(INK))
                            .text_color(rgb(0xffffff))
                            .rounded(px(10.))
                            .py(px(9.))
                            .px(px(15.))
                            .text_size(px(13.))
                            .child(icon("circle-check", 16.).text_color(rgb(0x85e3be)))
                            .child(message)
                            .when(self.queue.can_undo_remove(), |el| {
                                el.child(
                                    Button::new("undo-remove")
                                        .small()
                                        .ghost()
                                        .text_color(rgb(0x9ecbff))
                                        .icon(icon("undo-2", 15.))
                                        .label(tr("撤销", "Undo"))
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.undo_removal(cx)),
                                        ),
                                )
                            })
                            .with_animation("confirm", reveal(145), |el, t| el.opacity(t)),
                    ),
            )
        })
    }
}
