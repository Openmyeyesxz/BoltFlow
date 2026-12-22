//! 下载在 Tokio 运行时运行，GPUI 主线程只接收状态并负责交互。
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod artwork;
mod files;
mod instance;
mod license;
mod placement;
mod plan;
mod queue;
#[cfg(windows)]
mod startup;
mod tray;
mod ui;

use gpui_kit::{component::TitleBar, *};
use std::sync::{Arc, OnceLock, mpsc};
use tokio::{runtime::Handle, task::JoinHandle};

fn main() -> anyhow::Result<()> {
    run().inspect_err(|e| {
        warning(&format!(
            "{}\n{e:#}",
            boltflow::locale::tr(
                "BoltFlow 无法启动，请检查数据目录。",
                "BoltFlow could not start. Check the data folder."
            )
        ))
    })
}

// Windows 桌面版没有控制台。仅在不能通过主窗口报告的启动或退出错误时提示。
fn warning(message: &str) {
    #[cfg(windows)]
    {
        use windows_sys::{
            Win32::UI::WindowsAndMessaging::{MB_ICONWARNING, MB_OK, MessageBoxW},
            core::w,
        };
        let text: Vec<u16> = message.encode_utf16().chain([0]).collect();
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                w!("BoltFlow"),
                MB_OK | MB_ICONWARNING,
            );
        }
    }
    #[cfg(not(windows))]
    eprintln!("{message}");
}

struct Startup {
    runtime: Handle,
    lock: Arc<OnceLock<std::fs::File>>,
    finished: mpsc::Sender<String>,
}

impl Startup {
    // 已经同意的用户仍和图形初始化并行加载队列。首次使用只在明确确认后调用。
    fn load(
        &self,
        pending: Option<license::Pending>,
    ) -> JoinHandle<anyhow::Result<Option<queue::Queue>>> {
        let worker = self.runtime.clone();
        let lock = self.lock.clone();
        let finished = self.finished.clone();
        self.runtime.spawn_blocking(move || {
            if let Some(terms) = &pending {
                terms.accept()?;
            }
            let path = queue::location()?;
            let Some(file) = instance::acquire(&path)? else {
                return Ok(None);
            };
            let mut queue = queue::Queue::load(path.clone(), worker)?;
            if let Some(terms) = pending {
                // 便携目录在新用户下打开时保留已保存的偏好，手动切换的语言优先。
                if terms.switched
                    || (!path.exists() && !path.with_file_name("settings.json").exists())
                {
                    let mut prefs = queue.preferences.clone();
                    prefs.behavior.english = terms.english;
                    queue.set_defaults(queue.folder.clone(), queue.defaults, prefs)?;
                }
            }
            let _ = lock.set(file);
            queue.exit_signal = Some(finished);
            Ok(Some(queue))
        })
    }
}

fn window_options(positions: placement::WindowPositions, cx: &App) -> WindowOptions {
    let (bounds, display_id) = positions.main_window(cx);
    let initial = bounds.get_bounds().size;
    WindowOptions {
        display_id,
        window_bounds: Some(bounds),
        window_min_size: Some(size(
            px(800.).min(initial.width),
            px(510.).min(initial.height),
        )),
        ..TitleBar::window_options()
    }
}

fn run() -> anyhow::Result<()> {
    // 先确定本次登录会话的唯一桌面进程，再访问便携目录，重复启动不读写另一份配置。
    #[cfg(windows)]
    let Some(_session) = instance::session()? else {
        return Ok(());
    };
    let pending = license::Pending::current()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()?;
    // 保持目录锁直到退出写盘完成，即使主窗口已被销毁。
    let lock = Arc::new(OnceLock::new());
    let (finished, wait_for_exit) = mpsc::channel();
    let startup = Startup {
        runtime: runtime.handle().clone(),
        lock: lock.clone(),
        finished,
    };
    let loading = pending.is_none().then(|| startup.load(None));
    let main_thread = runtime.handle().clone();
    let error = std::rc::Rc::new(std::cell::Cell::new(None));
    let startup_error = error.clone();
    let app = application().with_assets(artwork::AppAssets);
    #[cfg(windows)]
    {
        // DirectWrite 的字体缓存与图形设备初始化相互独立。
        let text = app.text_system();
        runtime.spawn_blocking(move || ui::platform::prepare_font(&text));
    }
    app.run(move |cx| {
        init(cx);
        base::set_reduce_motion_preference(base::ReduceMotionPreference::Allow, cx);
        if let Some(terms) = pending {
            ui::set_language(terms.english);
            ui::platform::set_theme(queue::Appearance::System, cx);
            let options = window_options(Default::default(), cx);
            open_window(options, cx, move |window, cx| {
                window.set_window_title("BoltFlow");
                cx.new(|cx| ui::Welcome::new(terms, startup, window, cx))
            })
            .detach_and_log_err(cx);
            cx.activate(true);
            return;
        }
        let queue = match main_thread
            .block_on(loading.expect("returning user"))
            .map_err(anyhow::Error::from)
            .and_then(|q| q)
        {
            Ok(Some(queue)) => queue,
            Ok(None) => return cx.quit(),
            Err(err) => {
                startup_error.set(Some(err));
                cx.quit();
                return;
            }
        };
        let options = window_options(queue.preferences.windows, cx);
        open_window(options, cx, move |window, cx| {
            window.set_window_title("BoltFlow");
            ui::desktop(queue, window, cx)
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    if lock.get().is_none() {
        return error.take().map_or(Ok(()), Err);
    }
    // GPUI 会在短暂等待后返回，Tokio 关闭时会取消仍在执行的传输。
    // 先让下载和最终写盘共用原有的三秒退出预算，无待办时通道已经关闭。
    let budget = queue::EXIT_BUDGET;
    let start = std::time::Instant::now();
    let mut warnings = Vec::new();
    loop {
        match wait_for_exit.recv_timeout(budget.saturating_sub(start.elapsed())) {
            Ok(message) => warnings.push(message),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                warnings.push(
                    boltflow::locale::tr(
                        "保存超时，最后一部分进度可能未写入。请在下次启动时核对任务。",
                        "Saving timed out. Check the last download progress on the next launch.",
                    )
                    .to_owned(),
                );
                break;
            }
        }
    }
    runtime.shutdown_timeout(budget.saturating_sub(start.elapsed()));
    if !warnings.is_empty() {
        warning(&warnings.join("\n"));
    }
    error.take().map_or(Ok(()), Err)
}
