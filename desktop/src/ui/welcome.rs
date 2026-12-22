//! 在首窗显示许可全文。只有明确同意后才加载下载记录、注册托盘并读取剪贴板。
use super::*;
use crate::{Startup, license};
use gpui_kit::component::{WindowExt, scroll::ScrollableElement};

pub(crate) struct Welcome {
    terms: license::Pending,
    startup: Startup,
    starting: bool,
    failed: bool,
}

impl Welcome {
    pub(crate) fn new(
        terms: license::Pending,
        startup: Startup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        #[cfg(windows)]
        crate::tray::Tray::register_main(window);
        cx.observe_window_appearance(window, |_, _, cx| {
            platform::set_theme(Appearance::System, cx)
        })
        .detach();

        // 组件根视图就绪后只打开一次，重绘和切换语言都在原对话框内进行。
        cx.defer_in(window, |_, window, cx| {
            let owner = cx.entity();
            window.open_dialog(cx, move |dialog, window, cx| {
                let state = owner.read(cx);
                let english = state.terms.english;
                let busy = state.starting;
                let failed = state.failed;
                // 预留原生标题栏和上下边距，窄窗口仅缩短正文滚动区域。
                let viewport = window.viewport_size().height;
                let height =
                    (viewport - component::TITLE_BAR_HEIGHT - px(52.)).clamp(px(240.), px(640.));
                dialog
                    .margin_top((viewport + component::TITLE_BAR_HEIGHT - height) / 2.)
                    .w(px(640.))
                    .h(height)
                    .p(px(22.))
                    .title(Self::header(owner.clone(), english, busy))
                    .close_button(false)
                    .overlay_closable(false)
                    // Enter 不默认接受，Esc 等同于“不同意”。
                    .on_ok(|_, _, _| false)
                    .on_cancel(move |_, window, _| {
                        if !busy {
                            window.remove_window();
                        }
                        false
                    })
                    .content(move |content, _, _| {
                        content.min_h_0().overflow_hidden().child(
                            v_flex()
                                .size_full()
                                .overflow_y_scrollbar()
                                .id(if english { "terms-en" } else { "terms-zh" })
                                .child(Self::body(english)),
                        )
                    })
                    .footer(Self::footer(owner.clone(), busy, failed, cx))
            });
        });
        Self {
            terms,
            startup,
            starting: false,
            failed: false,
        }
    }

    fn header(language: Entity<Self>, english: bool, busy: bool) -> Div {
        let title = license::text(english).lines().next().unwrap_or("BoltFlow");
        h_flex()
            .w_full()
            .gap(px(12.))
            .child(app_mark(false, 28.))
            .child(
                div()
                    .flex_1()
                    .text_size(px(16.))
                    .text_color(tone(INK))
                    .child(title),
            )
            .child(
                Button::new("license-language")
                    .small()
                    .ghost()
                    .icon(icon("languages", 15.))
                    .label(tr("English", "简体中文"))
                    .text_color(tone(SUB))
                    .disabled(busy)
                    .on_click(move |_, window, cx| {
                        language.update(cx, |this, cx| {
                            this.terms.english = !this.terms.english;
                            this.terms.switched = true;
                            set_language(this.terms.english);
                            window.refresh();
                            cx.notify();
                        })
                    }),
            )
    }

    fn body(english: bool) -> Div {
        let lines = license::text(english).lines().skip(1);
        let mut body = v_flex()
            .w_full()
            // 浮动滚动条占用右侧空间，给每行末尾留出可读区域。
            .pr(px(16.))
            .flex_shrink_0()
            .gap(px(9.))
            .text_size(px(14.))
            .line_height(px(22.))
            .text_color(tone(INK));
        // 正文、标题与署名都来自随包的 LICENSE，按条目分段，方便滚动阅读。
        for line in lines.filter(|line| !line.is_empty()) {
            let heading = line
                .split_once(". ")
                .is_some_and(|(index, _)| index.parse::<u8>().is_ok());
            body = body.child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .when(heading, |el| {
                        el.mt(px(6.)).font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(line.starts_with("Copyright "), |el| {
                        el.text_size(px(13.)).text_color(tone(SUB))
                    })
                    .child(line),
            );
        }

        body
    }

    fn footer(accept: Entity<Self>, busy: bool, failed: bool, cx: &App) -> Div {
        v_flex()
            .w_full()
            .gap(px(8.))
            .border_t_1()
            .border_color(tone(LINE))
            .pt(px(13.))
            .when(failed, |el| {
                el.child(div().text_size(px(13.)).text_color(tone(RED)).child(tr(
                    "无法保存许可或打开数据目录，请检查权限后重试。",
                    "Check access to the license and data folders, then try again.",
                )))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap(px(10.))
                    .child(
                        Button::new("license-decline")
                            .label(tr("不同意", "Decline"))
                            .px(px(18.))
                            .disabled(busy)
                            .on_click(|_, w, _| w.remove_window()),
                    )
                    .child(
                        primary(Button::new("license-accept"), cx)
                            .label(tr("同意并继续", "Agree and continue"))
                            .px(px(18.))
                            .disabled(busy)
                            .on_click(move |_, w, cx| {
                                accept.update(cx, |this, cx| this.agree(w, cx))
                            }),
                    ),
            )
    }

    fn agree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.starting {
            return;
        }
        self.starting = true;
        self.failed = false;
        window.refresh();
        cx.notify();
        let load = self.startup.load(Some(self.terms.clone()));
        cx.spawn_in(window, async move |weak, cx| {
            let loaded = load.await.map_err(anyhow::Error::from).and_then(|x| x);
            let _ = weak.update_in(cx, |this, w, cx| match loaded {
                Ok(Some(queue)) => {
                    w.close_dialog(cx);
                    let main = desktop(queue, w, cx);
                    w.replace_root(cx, |window, cx| base::Root::new(main, window, cx));
                }
                Ok(None) => w.remove_window(),
                Err(_) => {
                    this.starting = false;
                    this.failed = true;
                    w.refresh();
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

impl Render for Welcome {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        shell(cx)
    }
}
