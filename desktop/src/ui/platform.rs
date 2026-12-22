//! 主窗口、托盘和悬浮窗共享同一队列。通知只在最终文件成功写入后发送。
use super::*;
use crate::{placement, queue::Appearance, tray::Command};
use std::{cell::Cell, time::Instant};

thread_local! { static DARK:Cell<bool>=const{Cell::new(false)}; }

// 以系统界面字体排版中英文，数字使用等宽字形，减少速度和倒计时变化时的横向跳动。
pub(super) fn ui_font(cx: &App) -> Font {
    interface_font(cx.text_system()).clone()
}

#[cfg(windows)]
pub(crate) fn prepare_font(text: &TextSystem) {
    text.prewarm_fonts(std::slice::from_ref(interface_font(text)));
}

fn interface_font(text: &TextSystem) -> &'static Font {
    static INTERFACE: std::sync::OnceLock<Font> = std::sync::OnceLock::new();
    INTERFACE.get_or_init(|| {
        #[cfg(windows)]
        let mut face = {
            let preferred = font("Segoe UI Variable Text");
            // 只接受直接命中的字体，缺失时沿用 Segoe UI。
            let mut face = text
                .get_font_for_id(text.resolve_font(&preferred))
                .filter(|found| found.family == preferred.family)
                .unwrap_or_else(|| font("Segoe UI"));
            face.fallbacks = Some(FontFallbacks::from_fonts(vec![
                "Microsoft YaHei UI".into(),
                "Microsoft YaHei".into(),
                "Noto Sans SC".into(),
            ]));
            face
        };
        #[cfg(not(windows))]
        let mut face = {
            let _ = text;
            let mut face = font(".SystemUIFont");
            #[cfg(target_os = "macos")]
            {
                face.fallbacks = Some(FontFallbacks::from_fonts(vec!["PingFang SC".into()]));
            }
            face
        };
        face.features = FontFeatures(std::sync::Arc::new(vec![("tnum".into(), 1)]));
        face
    })
}

// 所有自绘区域（含图表）与 GPUI Kit 的主题在 UI 线程上同步切换。
pub(super) fn tone(light: u32) -> Rgba {
    if !DARK.get() {
        return rgb(light);
    }
    rgb(match light {
        BG | 0xf8fafc => 0x151a23,
        INK => 0xe8eef8,
        SUB | 0x435268 => 0xabb9cb,
        LINE | 0xd7dfe9 | 0xdce4ee => 0x354152,
        BLUE => 0x7bb6ff,
        GREEN | 0x128070 => 0x63d6b3,
        RED => 0xff948a,
        SURFACE | 0xfafbfd | 0xf9fafc => 0x242e3c,
        0xFFFFFF => 0x202835,
        0xedf1f6 | 0xebf0f6 => 0x131c28,
        0xf6f9fe | 0xfcfdff => 0x243346,
        TINT | 0xdbeafe | 0xe0ebf9 => 0x263f60,
        0xfff4f2 => 0x40282d,
        0x9a6b2a => 0xeabc7b,
        0x5e6d94 | 0x46739c | 0x8496ae => 0x94b7e1,
        0x725cb0 => 0xb6a2ff,
        0xb8cfea | 0xb8ceed => 0x496895,
        c => c,
    })
}

pub(crate) fn set_theme(theme: Appearance, cx: &mut App) {
    let dark = match theme {
        Appearance::Dark => true,
        Appearance::Light => false,
        Appearance::System => matches!(
            cx.window_appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        ),
    };
    DARK.set(dark);
    component::Theme::change(
        if dark {
            component::ThemeMode::Dark
        } else {
            component::ThemeMode::Light
        },
        None,
        cx,
    );
    let family = ui_font(cx).family;
    component::Theme::update(cx, |theme| {
        theme.font_family = family.clone();
        theme.mono_font_family = family;
        // 停止输入后光标常亮。再次输入或移动光标时由组件恢复系统闪烁节奏。
        theme.cursor_blink =
            component::input::CursorBlink::default().with_idle_timeout(Duration::from_secs(5));
        theme.colors.ring = rgb(0x4384d8).into();
        theme.radius = px(7.);
        theme.colors.input = rgb(if dark { 0x40506a } else { 0xd5dee9 }).into();
    });
    cx.refresh_windows();
}

const MONITOR_HEIGHT: f32 = 50.;
const MONITOR_WIDTH: f32 = 154.;
const MONITOR_OPACITY: f32 = 0.86;
const MARK_SIZE: f32 = MONITOR_HEIGHT - 8.;

#[derive(Default)]
pub(super) struct WindowState {
    save_after: Option<Instant>,
    last_active: Option<Instant>,
    failures: Option<FailureBatch>,
    finished_until: Option<Instant>,
    visible: bool,
    last_tip: Option<(crate::queue::TransferSummary, bool)>,
    monitor_data: Option<Entity<MonitorData>>,
}

// 胶囊只订阅自己显示的内容。主窗口的每一帧进度、曲线和输入动画都不应唤醒它。
#[derive(Debug, PartialEq, Eq)]
struct MonitorData {
    count: usize,
    rate: String,
    retry: Option<u64>,
    finished: bool,
}

impl MonitorData {
    fn new(summary: crate::queue::TransferSummary, finished: bool) -> Self {
        Self {
            count: summary.active,
            rate: format!("{}/s", bytes(summary.speed)),
            retry: summary.next_retry.filter(|_| summary.active == 0),
            finished: finished && !summary.busy(),
        }
    }

    fn tooltip(&self) -> String {
        if self.count > 0 {
            let count = self.count;
            let rate = &self.rate;
            local_format!(
                "BoltFlow · {count} 个任务 · {rate}",
                "BoltFlow · Active {count} · {rate}"
            )
        } else if let Some(seconds) = self.retry {
            format!("BoltFlow · {}", list::countdown(seconds))
        } else {
            tr("BoltFlow · 打开下载管理器", "BoltFlow · Open downloads").into()
        }
    }
}

struct FailureBatch {
    count: usize,
    first: String,
    ready: Instant,
}

impl WindowState {
    fn tip_changed(&mut self, mut summary: crate::queue::TransferSummary, english: bool) -> bool {
        // 正在传输时不显示其他任务的重连倒计时。
        if summary.active > 0 {
            summary.next_retry = None;
        }
        let next = (summary, english);
        self.last_tip.replace(next) != Some(next)
    }

    // 只保留首个文件名和总数，避免将链接、路径或错误详情发送到系统通知。
    fn failure_notice(
        &mut self,
        enabled: bool,
        failed: Vec<String>,
        now: Instant,
    ) -> Option<String> {
        if !enabled {
            self.failures = None;
            return None;
        }
        let count = failed.len();
        if let Some(first) = failed.into_iter().next() {
            let ready = now + Duration::from_secs(1);
            let batch = self.failures.get_or_insert(FailureBatch {
                count: 0,
                first,
                ready,
            });
            batch.count += count;
            batch.ready = ready;
        }
        if self.failures.as_ref()?.ready > now {
            return None;
        }
        let FailureBatch { first, count, .. } = self.failures.take()?;
        Some(if count == 1 {
            first
        } else {
            local_format!(
                "{count} 个文件下载失败 · {first}",
                "{count} downloads failed · {first}"
            )
        })
    }

    fn show_monitor(&mut self, prefs: Behavior, active: bool, now: Instant) -> bool {
        if !prefs.floating {
            self.last_active = None;
            return false;
        }
        if active {
            self.last_active = Some(now);
        }
        !prefs.hide_idle
            || self
                .last_active
                .is_some_and(|last| now.duration_since(last) < Duration::from_secs(3))
    }
}

struct Monitor {
    owner: WeakEntity<Desktop>,
    data: Entity<MonitorData>,
    #[cfg(windows)]
    layer_alpha: Option<u8>,
}

impl Render for Monitor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // GPUI 同时跟踪图标与原生拖动区。只在指针进出触发的过渡期间请求动画帧。
        let opacity = motion::transition(
            "monitor-opacity",
            if window.is_window_hovered() {
                1.
            } else {
                MONITOR_OPACITY
            },
            transition(140),
            window,
            cx,
        );
        #[cfg(windows)]
        let opacity = crate::tray::monitor_opacity(window, &mut self.layer_alpha, opacity);
        let data = self.data.read(cx);
        let (count, retry, finished) = (data.count, data.retry, data.finished);
        let show = self.owner.clone();
        let capsule = h_flex()
            .font(ui_font(cx))
            .size_full()
            .opacity(opacity)
            .rounded_full()
            .bg(tone(0xffffff))
            .text_color(tone(INK))
            .border_1()
            .border_color(tone(LINE))
            // 加上 1 px 边框，图标在左侧圆弧内等距留白 4 px。
            .pl(px(3.))
            .child(
                Button::new("return")
                    .ghost()
                    .p_0()
                    .rounded(px(MARK_SIZE / 2.))
                    .with_size(px(MARK_SIZE))
                    .size(px(MARK_SIZE))
                    .child(app_mark(true, MARK_SIZE))
                    .accessibility_label(tr("打开 BoltFlow", "Open BoltFlow"))
                    .on_click(move |_, _, cx| {
                        let _ = show.update(cx, |app, cx| app.bring_back(cx));
                    }),
            )
            .child(
                v_flex()
                    .id("grip")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pl(px(10.))
                    .justify_center()
                    .cursor_move()
                    .window_control_area(WindowControlArea::Drag)
                    .when(!cfg!(windows), |area| {
                        area.on_mouse_down(MouseButton::Left, |_, w, _| w.start_window_move())
                    })
                    .when(finished, |s| {
                        s.child(
                            h_flex()
                                .gap(px(5.))
                                .text_color(tone(GREEN))
                                .text_size(px(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(icon("circle-check", 15.))
                                .child(tr("已完成", "Done"))
                                .with_animation("monitor-done", reveal(155), |el, t| el.opacity(t)),
                        )
                    })
                    .when(!finished, |s| {
                        s.child(
                            div()
                                .text_size(px(if retry.is_some() { 12.5 } else { 15. }))
                                .line_height(px(20.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(retry.map_or_else(|| data.rate.clone(), list::countdown)),
                        )
                        .child(
                            div()
                                .text_color(tone(SUB))
                                .text_size(px(11.))
                                .line_height(px(16.))
                                .child(if retry.is_some() {
                                    tr("连接中断", "Disconnected").to_owned()
                                } else if count == 0 {
                                    tr("空闲", "Idle").to_owned()
                                } else {
                                    local_format!("{count} 个任务下载中", "Active · {count}")
                                }),
                        )
                    }),
            );
        #[cfg(not(windows))]
        let capsule = {
            use gpui_kit::component::menu::{ContextMenuExt, PopupMenuItem};
            let owner = self.owner.clone();
            capsule.context_menu(move |menu, _, _| {
                let pause = owner.clone();
                let resume = owner.clone();
                let folder = owner.clone();
                menu.min_w(px(150.))
                    .item(PopupMenuItem::new(tr("全部暂停", "Pause all")).on_click(
                        move |_, _, cx| {
                            let _ = pause.update(cx, |app, cx| {
                                app.request_pause_all(cx);
                            });
                        },
                    ))
                    .item(PopupMenuItem::new(tr("全部继续", "Resume all")).on_click(
                        move |_, _, cx| {
                            let _ = resume.update(cx, |app, cx| {
                                app.pending_pause = None;
                                app.queue.resume_all();
                                cx.notify();
                            });
                        },
                    ))
                    .item(
                        PopupMenuItem::new(tr("打开下载目录", "Open downloads folder")).on_click(
                            move |_, _, cx| {
                                let _ = folder.update(cx, |app, cx| app.open_download_folder(cx));
                            },
                        ),
                    )
                    .item(
                        PopupMenuItem::new(tr("关闭悬浮窗", "Close floating window"))
                            .on_click(|_, w, _| w.remove_window()),
                    )
            })
        };
        capsule
    }
}

impl Desktop {
    pub(super) fn observe_bounds(&self, window: &mut Window, cx: &mut Context<Self>) {
        cx.observe_window_bounds(window, |this, window, cx| {
            this.remember_position(window, false, cx);
        })
        .detach();
    }

    fn remember_position(&mut self, window: &Window, monitor: bool, cx: &App) {
        let Some(position) = placement::Placement::capture(window, cx) else {
            return;
        };
        let windows = &mut self.queue.preferences.windows;
        let saved = if monitor {
            &mut windows.monitor
        } else {
            &mut windows.main
        };
        if *saved != Some(position) {
            *saved = Some(position);
            self.queue.position_changed();
            // 每次移动只更新内存。静止后再写盘，退出时由队列保存最后的位置。
            let at = Instant::now() + Duration::from_millis(500);
            if self.window_state.save_after.replace(at).is_none() {
                self.queue.wake.notify_one();
            }
        }
    }

    pub(super) fn bring_back(&self, cx: &mut Context<Self>) {
        self.tray.show();
        let _ = self.main.update(cx, |_, win, _| win.activate_window());
    }

    pub(super) fn forget_float(&mut self, cx: &mut Context<Self>) {
        self.monitor = None;
        self.window_state.monitor_data = None;
        self.window_state.last_active = None;
        self.window_state.finished_until = None;
        self.queue.set_floating(false);
        self.behavior.floating = self.queue.preferences.behavior.floating;
        self.tray.configure(
            self.queue.preferences.behavior.background,
            self.behavior.floating,
        );
        cx.notify();
    }

    pub(super) fn sync_windows(&mut self, cx: &mut Context<Self>) {
        let prefs = self.queue.preferences.behavior;
        self.tray.configure(prefs.background, prefs.floating);
        let summary = self.queue.transfer_summary();
        if !self
            .window_state
            .show_monitor(prefs, summary.busy(), Instant::now())
        {
            // 先清掉句柄，避免自动隐藏触发用户主动关闭时的偏好写入。
            if let Some(handle) = self.monitor.take() {
                self.window_state.monitor_data = None;
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            return;
        }
        #[cfg(windows)]
        if let Some(handle) = self.monitor {
            let _ = handle.update(cx, |_, w, _| placement::set_snap(w, prefs.snap_edges));
        }
        if self.monitor.is_some() || self.opening_float {
            return;
        }
        self.opening_float = true;
        let owner = cx.weak_entity();
        let finished = self.window_state.finished_until.is_some();
        let data = cx.new(|_| MonitorData::new(summary, finished));
        self.window_state.monitor_data = Some(data.clone());
        let (bounds, display_id) =
            self.queue
                .preferences
                .windows
                .floating_window(MONITOR_WIDTH, MONITOR_HEIGHT, cx);
        let task = cx.open_window(
            WindowOptions {
                display_id,
                window_bounds: Some(bounds),
                kind: WindowKind::PopUp,
                window_background: WindowBackgroundAppearance::Transparent,
                titlebar: None,
                focus: false,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            },
            move |window, cx| {
                window.set_window_title(tr("BoltFlow · 悬浮窗", "BoltFlow · Monitor"));
                #[cfg(windows)]
                let layer_alpha = crate::tray::attach_monitor(window, MONITOR_OPACITY);
                #[cfg(windows)]
                {
                    super::drop_links::attach(window);
                    placement::set_snap(window, prefs.snap_edges);
                }
                let monitor = cx.new(|cx| {
                    cx.observe(&data, |_, _, cx| cx.notify()).detach();
                    cx.observe_window_bounds(window, |this: &mut Monitor, w, cx| {
                        let _ = this.owner.update(cx, |desktop, cx| {
                            desktop.remember_position(w, true, cx);
                        });
                    })
                    .detach();
                    Monitor {
                        owner,
                        data,
                        #[cfg(windows)]
                        layer_alpha,
                    }
                });
                // 单独覆盖该窗口的 Root 背景，不改变主界面主题。
                cx.new(|cx| base::Root::new(monitor, window, cx).bg(rgba(0)))
            },
        );
        cx.spawn(async move |desktop, cx| {
            let result = task.await;
            let _ = desktop.update(cx, |this, cx| {
                this.opening_float = false;
                match result {
                    Ok(handle) => {
                        this.monitor = Some(handle.into());
                        this.sync_windows(cx);
                    }
                    Err(e) => {
                        this.forget_float(cx);
                        this.queue.notice = Some(local_format!(
                            "悬浮窗启动失败：{e}",
                            "Could not open floating window · {e}"
                        ));
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn next_tick(&self) -> Option<Duration> {
        let now = Instant::now();
        let ws = &self.window_state;
        let prefs = self.queue.preferences.behavior;
        let hide_at = ws
            .last_active
            .filter(|_| prefs.hide_idle && self.monitor.is_some() && !self.opening_float)
            .map(|last| last + Duration::from_secs(3));
        [
            ws.save_after,
            ws.finished_until,
            ws.failures.as_ref().map(|b| b.ready),
            hide_at,
        ]
        .into_iter()
        .flatten()
        .map(|at| at.saturating_duration_since(now))
        .chain(self.queue.poll_delay(ws.visible))
        .min()
    }

    pub(super) fn tick(&mut self, cx: &mut Context<Self>) {
        let (mut redraw, completed) = self.queue.tick();
        let visible = self.tray.visible();
        redraw |= visible && !self.window_state.visible;
        self.window_state.visible = visible;
        let now = Instant::now();
        if self.window_state.save_after.is_some_and(|when| now >= when) {
            self.window_state.save_after = None;
            redraw |= !self.queue.save_pending_settings();
        }
        let prefs = self.queue.preferences.behavior;
        let mut summary = self.queue.transfer_summary();
        let active = summary.busy();
        if active
            || !prefs.floating
            || self
                .window_state
                .finished_until
                .is_some_and(|end| end <= now)
        {
            self.window_state.finished_until = None;
        } else if self.monitor.is_some()
            && !completed.names.is_empty()
            && completed.failed.is_empty()
        {
            self.window_state.finished_until = Some(now + Duration::from_secs(2));
        }
        if prefs.floating && prefs.hide_idle {
            let show = self.window_state.show_monitor(prefs, active, now);
            if show != self.monitor.is_some() && !self.opening_float {
                self.sync_windows(cx);
            }
        }
        for command in self.tray.actions() {
            match command {
                Command::Show => self.bring_back(cx),
                Command::Pause => {
                    self.request_pause_all(cx);
                    summary = self.queue.transfer_summary();
                }
                Command::Resume => {
                    self.pending_pause = None;
                    self.queue.resume_all();
                    summary = self.queue.transfer_summary();
                }
                Command::OpenFolder => {
                    if !self.queue.folder.is_dir() {
                        self.bring_back(cx);
                    }
                    self.open_download_folder(cx);
                }
                Command::ToggleFloat => {
                    let show = !self.queue.preferences.behavior.floating;
                    if self.queue.set_floating(show) {
                        self.behavior.floating = show;
                        self.sync_windows(cx);
                    }
                }
                Command::Quit => {
                    self.quitting = true;
                    cx.quit();
                    return;
                }
            }
            redraw = true;
        }
        self.refresh_pause_warning();
        if !completed.names.is_empty() && self.queue.preferences.behavior.notify {
            let files = completed.names;
            let text = if files.len() == 1 {
                files[0].clone()
            } else {
                local_format!("{} 个文件已下载", "{} files downloaded", files.len())
            };
            if !self.tray.notify(&text, false) {
                self.queue.notice.get_or_insert_with(|| {
                    local_format!("下载完成 · {text}", "Download complete · {text}")
                });
            } else {
                self.confirm(tr("下载完成", "Download complete"), cx);
            }
        }
        if let Some(text) =
            self.window_state
                .failure_notice(prefs.notify_failure, completed.failed, now)
            && !self.tray.notify(&text, true)
        {
            self.queue.notice.get_or_insert_with(|| {
                local_format!("下载失败 · {text}", "Download failed · {text}")
            });
            redraw = true;
        }
        for folder in completed.folders {
            cx.open_with_system(&folder);
        }
        // 保留正在编辑的表单和首页链接草稿，避免自动退出丢失输入。
        if completed.quit && can_auto_quit(self.page, &self.link.read(cx).value()) {
            self.quitting = true;
            cx.quit();
            return;
        }
        // 最后一项重连被用户暂停后队列已无定时器，本轮仍要把倒计时切回空闲。
        let state = &mut self.window_state;
        let tip_changed = state.tip_changed(summary, boltflow::locale::english());
        let finished = !summary.busy() && state.finished_until.is_some();
        if tip_changed
            || state
                .monitor_data
                .as_ref()
                .is_some_and(|data| data.read(cx).finished != finished)
        {
            let next = MonitorData::new(summary, finished);
            if tip_changed {
                self.tray.tooltip(next.tooltip());
            }
            if let Some(data) = &state.monitor_data
                && data.read(cx) != &next
            {
                data.write(cx, next);
            }
        }
        if visible && redraw {
            cx.notify();
        }
    }
}

// 任务列表和首页共用同一个输入草稿，离开首页不会提交它。
fn can_auto_quit(page: Page, draft: &str) -> bool {
    matches!(page, Page::Home | Page::List) && draft.trim().is_empty()
}
