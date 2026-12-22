//! 下载设置。常规、队列、网络与桌面即时生效。系统开关保留独立草稿。
use super::*;
use anyhow::{Result, ensure};
use gpui_kit::component::WindowExt;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ProxyMode {
    System,
    Direct,
    Custom,
}

impl ProxyMode {
    pub(super) fn from_saved(value: &str) -> Self {
        match value {
            "" => Self::System,
            "direct" => Self::Direct,
            _ => Self::Custom,
        }
    }
    pub(super) fn address(self, value: &str) -> Result<String> {
        match self {
            Self::System => Ok(String::new()),
            Self::Direct => Ok("direct".into()),
            Self::Custom => {
                let trimmed = value.trim();
                ensure!(
                    !trimmed.is_empty() && trimmed != "direct",
                    tr(
                        "请输入代理地址，或选择跟随系统、直连",
                        "Enter a proxy address or choose System or Direct"
                    )
                );
                Ok(trimmed.to_owned())
            }
        }
    }
}

const CONTROL: f32 = 384.;
const ROW_HEIGHT: f32 = 56.;

/// 保留原生按钮的键盘焦点和辅助功能标签，底层滑块只绘制选中位置。
fn choices<const N: usize>(
    id: &'static str,
    labels: [impl Into<SharedString>; N],
    selected: usize,
    width: f32,
    window: &mut Window,
    cx: &mut Context<Desktop>,
    select: impl Fn(&mut Desktop, usize, &mut Window, &mut Context<Desktop>) + Copy + 'static,
) -> Div {
    let step = (width - 6.) / N as f32;
    let slide = motion::transition(id, selected as f32, transition(185), window, cx);
    let mut strip = h_flex()
        .relative()
        .flex_shrink_0()
        .w(px(width))
        .h(px(34.))
        .px(px(3.))
        .rounded(px(9.))
        .bg(tone(0xedf1f6))
        .child(
            div()
                .absolute()
                .top(px(3.))
                .left(px(3. + step * slide))
                .h(px(28.))
                .w(px(step))
                .bg(tone(0xffffff))
                .rounded(px(7.))
                .shadow_sm(),
        );
    for (i, label) in labels.into_iter().enumerate() {
        let active = i == selected;
        strip = strip.child(
            Button::new((id, i))
                .ghost()
                .small()
                .rounded(px(7.))
                .px(px(4.))
                .when(id == "settings-tab" && i == super::settings::SYSTEM, |b| {
                    b.accessibility_label(tr("系统设置", "System settings"))
                })
                .when(id == "idle", |b| {
                    b.accessibility_label(if i == 1 {
                        tr("开启空闲隐藏", "Enable idle hide")
                    } else {
                        tr("关闭空闲隐藏", "Disable idle hide")
                    })
                })
                .when(id == "ramp" && i == 1, |b| {
                    b.tooltip(tr(
                        "按网速和服务器响应自动调整，不超过连接上限",
                        "Adjust to speed and server response within the connection limit",
                    ))
                })
                .label(label)
                .toggled(active)
                .w(px(step))
                .h(px(28.))
                .flex_shrink_0()
                .text_size(px(13.))
                .when(active, |b| {
                    b.text_color(tone(BLUE)).font_weight(FontWeight::SEMIBOLD)
                })
                .when(!active, |b| b.text_color(tone(SUB)))
                .on_click(cx.listener(move |this, _, w, cx| {
                    select(this, i, w, cx);
                    if id != "settings-tab"
                        && !(this.page == Page::Defaults
                            && this.settings_index == super::settings::SYSTEM)
                    {
                        this.apply_choice(w, cx);
                    }
                    cx.notify();
                })),
        );
    }
    strip
}

fn setting(glyph: &'static str, title: &'static str, control: impl IntoElement) -> Div {
    h_flex()
        .h(px(ROW_HEIGHT))
        .w_full()
        .gap(px(11.))
        .flex_shrink_0()
        .child(icon(glyph, 17.).text_color(tone(SUB)))
        .child(div().text_color(tone(INK)).child(title))
        .child(div().flex_1())
        .child(control)
}

fn hint(text: &'static str) -> Div {
    div()
        .text_size(px(12.))
        .text_color(tone(SUB))
        .line_height(px(19.))
        .child(text)
}

fn license_row(name: &'static str, license: &'static str, text: &'static str) -> Div {
    h_flex()
        .h(px(ROW_HEIGHT - 6.))
        .justify_between()
        .child(name)
        .child(
            Button::new(license)
                .small()
                .ghost()
                .text_color(tone(BLUE))
                .label(license)
                .tooltip(tr("查看许可原文", "Read license"))
                .on_click(move |_, window, cx| {
                    window.open_dialog(cx, move |dialog, _, _| {
                        dialog
                            .centered()
                            .w(px(620.))
                            .title(format!("{name} · {license}"))
                            .close_button(false)
                            .child(
                                div()
                                    .w_full()
                                    .flex_shrink_0()
                                    .text_size(px(13.))
                                    .line_height(px(20.))
                                    .child(text),
                            )
                            .footer(
                                h_flex().justify_end().child(
                                    Button::new("close-license")
                                        .ghost()
                                        .label(tr("关闭", "Close"))
                                        .accessibility_label(tr("关闭许可", "Close license"))
                                        .on_click(|_, window, cx| window.close_dialog(cx)),
                                ),
                            )
                    });
                }),
        )
}

fn about(body: Div) -> Div {
    let os = match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "ARM64",
        other => other,
    };
    let version = env!("CARGO_PKG_VERSION");
    let identity = h_flex()
        .gap(px(16.))
        .h(px(2. * ROW_HEIGHT))
        .child(app_mark(false, 52.))
        .child(
            v_flex()
                .gap(px(3.))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(21.))
                        .child("BoltFlow"),
                )
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(tone(SUB))
                        .child(local_format!(
                            "版本 {version} · {os} {arch}",
                            "Version {version} · {os} {arch}"
                        )),
                ),
        );
    body.child(identity)
        .child(div().border_t_1().border_color(tone(LINE)))
        .child(license_row(
            env!("BOLTFLOW_COPYRIGHT"),
            tr("个人非商业许可", "Personal non-commercial license"),
            crate::license::text(boltflow::locale::english()),
        ))
        .child(license_row(
            "GPUI · GPUI Kit",
            "Apache 2.0",
            include_str!("../../assets/LICENSE-APACHE"),
        ))
        .child(license_row(
            tr("Lucide 图标", "Lucide icons"),
            "ISC / MIT",
            include_str!("../../assets/LICENSE-LUCIDE"),
        ))
}

impl Desktop {
    pub(super) fn settings_tabs(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        choices(
            "settings-tab",
            [
                tr("常规", "General"),
                tr("队列", "Queue"),
                tr("网络", "Network"),
                tr("桌面", "Desktop"),
                tr("系统", "System"),
                tr("关于", "About"),
            ],
            self.settings_index,
            452.,
            window,
            cx,
            |this, index, w, cx| {
                if this.settings_index == index {
                    return;
                }
                this.flush_limit(w, cx);
                this.settings_index = index;
                this.error = None;
                this.focus.focus(w, cx);
            },
        )
    }

    pub(super) fn transfer_fields(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let index = boltflow::CONNECTIONS
            .iter()
            .position(|&n| n == self.connections)
            .unwrap_or(0);
        let connection = choices(
            "connections",
            boltflow::CONNECTIONS.map(|n| n.to_string()),
            index,
            CONTROL,
            window,
            cx,
            |this, i, _, _| this.connections = boltflow::CONNECTIONS[i],
        );
        let mut limit = h_flex()
            .gap(px(4.))
            .w(px(CONTROL))
            .flex_shrink_0()
            .child(
                div().w(px(146.)).flex_shrink_0().child(
                    Input::new(&self.speed).suffix(
                        div()
                            .text_size(px(12.))
                            .text_color(tone(SUB))
                            .child("KiB/s"),
                    ),
                ),
            )
            .child(div().flex_1());
        let raw = self.speed.read(cx).value();
        let value = if raw.trim().is_empty() {
            Some(0)
        } else {
            raw.trim().parse::<u64>().ok()
        };
        for (i, (number, name)) in [
            (0, tr("不限速", "Unlimited")),
            (1024, "1 MiB/s"),
            (5120, "5 MiB/s"),
        ]
        .into_iter()
        .enumerate()
        {
            limit = limit.child(
                Button::new(("limit", i))
                    .small()
                    .ghost()
                    .px(px(5.))
                    .text_size(px(12.))
                    .label(name)
                    .toggled(value == Some(number))
                    .when(value == Some(number), |b| {
                        b.bg(tone(TINT)).text_color(tone(BLUE))
                    })
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.speed.update(cx, |input, cx| {
                            input.set_value(
                                if number == 0 {
                                    String::new()
                                } else {
                                    number.to_string()
                                },
                                w,
                                cx,
                            )
                        });
                        this.apply_input(super::settings::InputKind::Speed, cx);
                        cx.notify();
                    })),
            );
        }
        let mut rows = v_flex()
            .w_full()
            .child(setting(
                "waypoints",
                tr("连接上限", "Connections"),
                connection,
            ))
            .child(setting("gauge", tr("任务限速", "Per-file limit"), limit));
        if matches!(self.page, Page::Defaults | Page::New) {
            let ramp = choices(
                "ramp",
                [tr("固定", "Fixed"), tr("智能调节", "Adaptive")],
                usize::from(self.ramp),
                CONTROL,
                window,
                cx,
                |this, i, _, _| this.ramp = i == 1,
            );
            rows = rows.child(setting("activity", tr("连接模式", "Connection mode"), ramp));
        }
        rows
    }

    pub(super) fn defaults_body(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let mut body = v_flex().w_full().min_h(px(5. * ROW_HEIGHT + 1.));
        if self.settings_index == super::settings::ABOUT {
            return about(body);
        }
        if self.settings_index == super::settings::SYSTEM {
            let toggle = |id,
                          enabled,
                          w: &mut Window,
                          cx: &mut Context<Self>,
                          change: fn(&mut Self, bool)| {
                choices(
                    id,
                    [tr("关闭", "Off"), tr("开启", "On")],
                    usize::from(enabled),
                    CONTROL,
                    w,
                    cx,
                    move |this, i, _, _| change(this, i == 1),
                )
            };
            #[cfg(windows)]
            {
                body = match &self.login {
                    Ok((_, value)) => body.child(setting(
                        "power",
                        tr("登录时启动", "Start at sign-in"),
                        toggle("sign-in", *value, window, cx, |this, on| {
                            if let Ok((_, enabled)) = &mut this.login {
                                *enabled = on;
                            }
                        }),
                    )),
                    Err(error) => body.child(
                        div()
                            .text_size(px(12.))
                            .text_color(tone(SUB))
                            .child(error.clone()),
                    ),
                };
            }
            return body
                .child(setting(
                    "refresh-cw",
                    tr("启动时恢复下载", "Resume on launch"),
                    toggle(
                        "restore",
                        self.system.resume_on_launch,
                        window,
                        cx,
                        |this, on| this.system.resume_on_launch = on,
                    ),
                ))
                .child(setting(
                    "clipboard",
                    tr("剪贴板自动填入", "Fill from clipboard"),
                    toggle(
                        "clipboard",
                        self.system.clipboard,
                        window,
                        cx,
                        |this, on| this.system.clipboard = on,
                    ),
                ))
                .child(setting(
                    "eye-off",
                    tr("空闲隐藏悬浮窗", "Hide when idle"),
                    toggle("idle", self.system.hide_idle, window, cx, |this, on| {
                        this.system.hide_idle = on
                    }),
                ))
                .child(setting(
                    "magnet",
                    tr("悬浮窗边缘吸附", "Snap to edges"),
                    toggle("snap", self.system.snap_edges, window, cx, |this, on| {
                        this.system.snap_edges = on
                    }),
                ));
        }
        if self.settings_index == 1 {
            let limit = choices(
                "parallel",
                ["1", "2", "3", "4", "5", "6", "7", "8"],
                self.behavior.parallel - 1,
                CONTROL,
                window,
                cx,
                |this, i, _, _| this.behavior.parallel = i + 1,
            );
            let cap = h_flex()
                .w(px(CONTROL))
                .gap(px(10.))
                .child(
                    div().w(px(162.)).child(
                        Input::new(&self.global_limit).cleanable(true).suffix(
                            div()
                                .text_size(px(12.))
                                .text_color(tone(SUB))
                                .child("KiB/s"),
                        ),
                    ),
                )
                .child(hint(tr(
                    "全部任务合计，0 为不限速",
                    "All files. 0 = unlimited",
                )));
            let recovery = choices(
                "reconnect",
                [
                    tr("手动重试", "Manual retry"),
                    tr("自动重连", "Auto reconnect"),
                ],
                usize::from(self.behavior.reconnect),
                CONTROL,
                window,
                cx,
                |this, i, _, _| this.behavior.reconnect = i == 1,
            );
            let after_download = choices(
                "after-download",
                [
                    tr("不操作", "Do nothing"),
                    tr("打开文件夹", "Open folder"),
                    tr("退出应用", "Quit app"),
                ],
                self.behavior.after_download as usize,
                CONTROL,
                window,
                cx,
                |this, i, _, _| {
                    this.behavior.after_download = [
                        AfterDownload::Nothing,
                        AfterDownload::OpenFolder,
                        AfterDownload::Quit,
                    ][i];
                },
            );
            let details = div()
                .border_t_1()
                .border_color(tone(LINE))
                .pt(px(12.))
                .child(hint(tr(
                    "调低并发数时，正在下载的文件会继续传输。定时任务到点后排队。",
                    "Lower limits let active files finish. Scheduled files queue at start time.",
                )))
                .child(hint(if self.behavior.reconnect {
                    tr(
                        "断网后自动重试，手动暂停的任务保持暂停。",
                        "Reconnects automatically. Manually paused downloads stay paused.",
                    )
                } else {
                    tr(
                        "断网后，可在任务列表里手动重试。",
                        "Retry interrupted transfers from the download list.",
                    )
                }));
            return body
                .child(setting(
                    "layers",
                    tr("同时下载文件数", "Concurrent downloads"),
                    limit,
                ))
                .child(setting("gauge", tr("全局限速", "Total speed limit"), cap))
                .child(setting(
                    "cable",
                    tr("网络断开", "Connection loss"),
                    recovery,
                ))
                .child(setting(
                    "circle-check",
                    tr("下载完成后", "After download"),
                    after_download,
                ))
                .child(details);
        }
        if self.settings_index == 3 {
            let language = choices(
                "language",
                ["简体中文", "English"],
                usize::from(self.behavior.english),
                CONTROL,
                window,
                cx,
                |this, i, _, _| this.behavior.english = i == 1,
            );
            let theme = choices(
                "theme",
                [
                    tr("跟随系统", "System"),
                    tr("浅色", "Light"),
                    tr("深色", "Dark"),
                ],
                self.behavior.theme as usize,
                CONTROL,
                window,
                cx,
                |this, i, _, _| {
                    this.behavior.theme =
                        [Appearance::System, Appearance::Light, Appearance::Dark][i];
                },
            );
            let background = choices(
                "background",
                [
                    tr("退出程序", "Quit"),
                    tr("最小化到托盘", "Minimize to tray"),
                ],
                usize::from(self.behavior.background),
                CONTROL,
                window,
                cx,
                |this, i, _, _| this.behavior.background = i == 1,
            );
            let notify = choices(
                "notification",
                [
                    tr("关闭", "Off"),
                    tr("仅完成", "Done"),
                    tr("仅失败", "Failed"),
                    tr("全部", "Both"),
                ],
                usize::from(self.behavior.notify) + 2 * usize::from(self.behavior.notify_failure),
                CONTROL,
                window,
                cx,
                |this, i, _, _| {
                    this.behavior.notify = i & 1 != 0;
                    this.behavior.notify_failure = i & 2 != 0;
                },
            );
            let floating = choices(
                "monitor",
                [tr("隐藏", "Hide"), tr("显示", "Show")],
                usize::from(self.behavior.floating),
                CONTROL,
                window,
                cx,
                |this, i, _, _| this.behavior.floating = i == 1,
            );
            return body
                .child(setting("languages", "语言 / Language", language))
                .child(setting("palette", tr("外观", "Theme"), theme))
                .when(self.tray.ready(), |el| {
                    el.child(setting(
                        "monitor",
                        tr("关闭主窗口时", "On window close"),
                        background,
                    ))
                })
                .child(setting("bell", tr("下载通知", "Notifications"), notify))
                .child(setting(
                    "panels-top-left",
                    tr("桌面悬浮窗", "Floating window"),
                    floating,
                ))
                .child(
                    h_flex()
                        .h(px(ROW_HEIGHT))
                        .justify_between()
                        .child(hint(if self.tray.ready() {
                            tr(
                                "点击托盘图标返回，右键可退出程序。",
                                "Click the tray icon to open. Right-click to quit.",
                            )
                        } else {
                            tr(
                                "托盘不可用，关闭主窗口将退出。",
                                "Tray unavailable. Closing the window quits the app.",
                            )
                        }))
                        .child(
                            Button::new("quit-app")
                                .small()
                                .ghost()
                                .label(tr("退出 BoltFlow", "Quit BoltFlow"))
                                .on_click(|_, _, cx| cx.quit()),
                        ),
                );
        }
        if self.settings_index == 2 {
            let mode = choices(
                "proxy-type",
                [
                    tr("跟随系统", "System"),
                    tr("直连", "Direct"),
                    tr("自定义", "Custom"),
                ],
                self.proxy_mode as usize,
                CONTROL,
                window,
                cx,
                |this, i, w, cx| {
                    this.proxy_mode = [ProxyMode::System, ProxyMode::Direct, ProxyMode::Custom][i];
                    this.error = None;
                    if this.proxy_mode == ProxyMode::Custom {
                        this.proxy.update(cx, |s, cx| s.focus(w, cx));
                    }
                },
            );
            body = body.child(setting("globe", tr("代理连接", "Proxy"), mode));
            let detail = match self.proxy_mode {
                ProxyMode::System => tr(
                    "使用电脑当前的代理设置。",
                    "Use your system proxy settings.",
                ),
                ProxyMode::Direct => tr(
                    "下载时直接连接文件服务器。",
                    "Connect directly to the file server.",
                ),
                ProxyMode::Custom => tr(
                    "支持 HTTP、HTTPS、SOCKS4 和 SOCKS5，地址需包含协议和端口。",
                    "HTTP, HTTPS, SOCKS4 or SOCKS5. Include the scheme and port.",
                ),
            };
            if self.proxy_mode == ProxyMode::Custom {
                body = body.child(setting(
                    "server",
                    tr("代理地址", "Proxy URL"),
                    div()
                        .w(px(CONTROL))
                        .child(Input::new(&self.proxy).cleanable(true)),
                ));
            }
            body.child(div().pl(px(28.)).pb(px(21.)).child(hint(detail)))
                .child(
                    div()
                        .border_t_1()
                        .border_color(tone(LINE))
                        .pt(px(8.))
                        .child(setting(
                            "monitor",
                            "User-Agent",
                            div()
                                .w(px(CONTROL))
                                .child(Input::new(&self.user_agent).cleanable(true)),
                        ))
                        .child(div().pl(px(28.)).child(hint(tr(
                            "网站用它识别下载客户端。一般保留默认值即可。",
                            "Identifies BoltFlow to websites. The default works for most sites.",
                        )))),
                )
        } else {
            let save_mode = choices(
                "organize",
                [
                    tr("直接保存", "One folder"),
                    tr("按类型建文件夹", "Sort by type"),
                ],
                usize::from(self.folders),
                CONTROL,
                window,
                cx,
                |this, i, _, _| this.folders = i == 1,
            );
            body.child(setting(
                "folder-open",
                tr("默认目录", "Download folder"),
                self.folder_control(cx),
            ))
            .child(setting(
                "folder-tree",
                tr("文件归档", "Organize files"),
                save_mode,
            ))
            .child(
                div()
                    .border_t_1()
                    .border_color(tone(LINE))
                    .child(self.transfer_fields(window, cx)),
            )
        }
    }
}
