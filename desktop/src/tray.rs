//! Windows 通知区。仅在图标注册成功时接管主窗口的关闭动作。
//! 应用事件由 UI 线程消费，系统窗口回调不直接借用 GPUI 的视图对象。
#[derive(Debug, Clone, Copy)]
pub enum Command {
    Show,
    ToggleFloat,
    Pause,
    Resume,
    OpenFolder,
    Quit,
}

#[cfg(windows)]
pub use native::{Tray, attach_monitor, monitor_opacity, wake};

#[cfg(windows)]
mod native {
    use super::Command;
    use boltflow::locale::tr;
    use gpui_kit::Window;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::{
        cell::{Cell, RefCell},
        ptr,
    };
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{ClientToScreen, CreateRoundRectRgn, DeleteObject, SetWindowRgn},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture},
            Shell::*,
            WindowsAndMessaging::*,
        },
    };
    use windows_sys::core::{PCWSTR, w};
    const CALLBACK: u32 = WM_APP + 0x512;
    const RESTORE: u32 = WM_APP + 0x513;
    thread_local! {
        static ACTIONS:RefCell<Vec<Command>>=const{ RefCell::new(Vec::new()) };
        static WAKE:RefCell<std::sync::Weak<tokio::sync::Notify>>=const{RefCell::new(std::sync::Weak::new())};
        static BACKGROUND:Cell<bool>=const{Cell::new(false)};
        static FLOAT:Cell<bool>=const{Cell::new(false)};
        static INSTALLED:Cell<bool>=const{Cell::new(false)};
        static RESTART:Cell<u32>=const{Cell::new(0)};
        static PRESS:Cell<Option<Press>>=const{Cell::new(None)};
    }

    pub fn wake() {
        if let Some(signal) = WAKE.with_borrow(|w| w.upgrade()) {
            signal.notify_one();
        }
    }

    // 胶囊只有一个。在原生客户区保留按下时的相对坐标，移动时不让图标跳到指针中心。
    #[derive(Clone, Copy)]
    struct Press {
        x: i32,
        y: i32,
        moved: bool,
        icon: bool,
    }

    fn client_point(l: LPARAM) -> (i32, i32) {
        (l as i16 as i32, (l >> 16) as i16 as i32)
    }

    impl Press {
        fn motion(&mut self, x: i32, y: i32, threshold: i32) -> Option<(i32, i32)> {
            let (dx, dy) = (x - self.x, y - self.y);
            self.moved |= dx.abs() >= threshold || dy.abs() >= threshold;
            self.moved.then_some((dx, dy))
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }
    fn label(dst: &mut [u16], src: &str) {
        for (v, c) in dst
            .iter_mut()
            .take(src.encode_utf16().count())
            .zip(src.encode_utf16())
        {
            *v = c;
        }
        dst[dst.len() - 1] = 0;
    }
    const MAIN_WINDOW: PCWSTR = w!("BoltFlow.MainWindow");

    // 旧版在主窗口上登记 BoltFlow.<程序路径>。仅检查属性名，不读取旧版的配置。
    unsafe extern "system" fn find_legacy(
        _: HWND,
        name: PCWSTR,
        value: *mut std::ffi::c_void,
        result: usize,
    ) -> i32 {
        // EnumPropsExW 也可能提供整数原子。逐字比较，遇到短名称的 NUL 即停止。
        if name as usize > 0xffff
            && value as usize == 1
            && "BoltFlow."
                .encode_utf16()
                .enumerate()
                .all(|(i, ch)| unsafe { *name.add(i) == ch })
        {
            unsafe {
                *(result as *mut bool) = true;
            }
            return 0;
        }
        1
    }
    fn info(hwnd: HWND) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as _,
            hWnd: hwnd,
            uID: 1,
            ..Default::default()
        }
    }

    fn install(hwnd: HWND) -> bool {
        let mut data = info(hwnd);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        data.uCallbackMessage = CALLBACK;
        label(
            &mut data.szTip,
            tr(
                "BoltFlow · 单击打开，右键管理下载",
                "BoltFlow · Click to open, right-click for options",
            ),
        );
        unsafe {
            data.hIcon = LoadIconW(GetModuleHandleW(ptr::null()), 1usize as *const u16);
            if data.hIcon.is_null() {
                data.hIcon = LoadIconW(ptr::null_mut(), IDI_APPLICATION);
            }
            Shell_NotifyIconW(NIM_ADD, &data) != 0
        }
    }

    fn show(hwnd: HWND) {
        unsafe {
            // 由窗口所属线程处理，先恢复可见性，再激活。已显示的最大化窗口保持原样。
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else if IsWindowVisible(hwnd) == 0 {
                ShowWindow(hwnd, SW_SHOW);
            }
            SetForegroundWindow(hwnd);
        }
    }

    // 托盘和悬浮窗使用同一种系统菜单，避免把菜单裁在很小的悬浮窗内。
    fn popup(hwnd: HWND, items: &[&str], cursor: POINT) -> i32 {
        unsafe {
            let m = CreatePopupMenu();
            if m.is_null() {
                return 0;
            }
            for (i, name) in items.iter().enumerate() {
                AppendMenuW(
                    m,
                    if name.is_empty() {
                        MF_SEPARATOR
                    } else {
                        MF_STRING
                    },
                    i + 1,
                    wide(name).as_ptr(),
                );
            }
            SetForegroundWindow(hwnd);
            let result = TrackPopupMenu(
                m,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                cursor.x,
                cursor.y,
                0,
                hwnd,
                ptr::null(),
            );
            DestroyMenu(m);
            PostMessageW(hwnd, WM_NULL, 0, 0);
            result
        }
    }

    fn dispatch(command: Command) {
        ACTIONS.with_borrow_mut(|events| events.push(command));
        wake();
    }

    fn menu(hwnd: HWND) {
        let float_label = if FLOAT.get() {
            tr("关闭悬浮窗", "Close floating window")
        } else {
            tr("显示悬浮窗", "Show floating window")
        };
        let mut cursor = POINT::default();
        unsafe {
            GetCursorPos(&mut cursor);
        }
        let command = match popup(
            hwnd,
            &[
                tr("打开 BoltFlow", "Open BoltFlow"),
                float_label,
                tr("全部暂停", "Pause all"),
                tr("全部继续", "Resume all"),
                "",
                tr("退出 BoltFlow", "Quit BoltFlow"),
            ],
            cursor,
        ) {
            1 => return show(hwnd),
            2 => Command::ToggleFloat,
            3 => Command::Pause,
            4 => Command::Resume,
            6 => Command::Quit,
            _ => return,
        };
        dispatch(command);
    }

    fn window_handle(window: &Window) -> HWND {
        match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(raw)) => raw.hwnd.get() as HWND,
            _ => ptr::null_mut(),
        }
    }

    // 根据实际窗口像素裁切，换到不同缩放比例的屏幕后圆弧和点击范围仍然一致。
    fn shape_monitor(hwnd: HWND) {
        let mut rect = RECT::default();
        let mut client = RECT::default();
        let mut origin = POINT::default();
        unsafe {
            if GetWindowRect(hwnd, &mut rect) == 0
                || GetClientRect(hwnd, &mut client) == 0
                || ClientToScreen(hwnd, &mut origin) == 0
            {
                return;
            }
            // 窗口区域使用外框坐标，GPUI 绘制在客户区。两者相差系统的隐形边框。
            let x = origin.x - rect.left;
            let y = origin.y - rect.top;
            let width = client.right;
            let height = client.bottom;
            if width <= 0 || height <= 0 {
                return;
            }
            let region = CreateRoundRectRgn(x, y, x + width + 1, y + height + 1, height, height);
            // 设置成功后区域归 Windows 所有。
            if !region.is_null() && SetWindowRgn(hwnd, region, 1) == 0 {
                DeleteObject(region);
            }
        }
    }

    unsafe extern "system" fn monitor_events(
        hwnd: HWND,
        msg: u32,
        w: WPARAM,
        l: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        match msg {
            WM_SIZE if w != SIZE_MINIMIZED as usize => shape_monitor(hwnd),
            WM_LBUTTONDOWN => {
                let (x, y) = client_point(l);
                let mut client = RECT::default();
                unsafe {
                    GetClientRect(hwnd, &mut client);
                    SetCapture(hwnd);
                }
                PRESS.set(Some(Press {
                    x,
                    y,
                    moved: false,
                    icon: x < client.bottom,
                }));
                return 0;
            }
            // 捕获时系统也会投递无按键的移动消息，只响应 MK_LBUTTON。
            WM_MOUSEMOVE if w & 1 != 0 && PRESS.get().is_some() => {
                let mut pressed = PRESS.get().unwrap();
                let (x, y) = client_point(l);
                let mut client = RECT::default();
                unsafe {
                    GetClientRect(hwnd, &mut client);
                }
                // 阈值按胶囊高度缩放，约移动 4 个逻辑像素后进入拖动。
                let threshold = (client.bottom * 4 / 50).max(1);
                if let Some((dx, dy)) = pressed.motion(x, y, threshold) {
                    PRESS.set(Some(pressed));
                    let mut frame = RECT::default();
                    unsafe {
                        if GetWindowRect(hwnd, &mut frame) != 0 {
                            SetWindowPos(
                                hwnd,
                                ptr::null_mut(),
                                frame.left + dx,
                                frame.top + dy,
                                0,
                                0,
                                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOSIZE,
                            );
                        }
                    }
                }
                return 0;
            }
            WM_LBUTTONUP if PRESS.get().is_some() => {
                let pressed = PRESS.take().unwrap();
                unsafe {
                    ReleaseCapture();
                }
                if pressed.moved {
                    unsafe {
                        PostMessageW(hwnd, crate::placement::DRAG_END, 0, 0);
                    }
                } else if pressed.icon {
                    dispatch(Command::Show);
                }
                return 0;
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => PRESS.set(None),
            WM_RBUTTONDOWN | WM_NCRBUTTONDOWN => return 0,
            // 交给系统把鼠标位置转换成屏幕坐标并发送 WM_CONTEXTMENU。
            WM_RBUTTONUP => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
            // 速度区是原生拖动区，右键消息已经带有屏幕坐标。
            WM_CONTEXTMENU | WM_NCRBUTTONUP => {
                let mut cursor = POINT {
                    x: l as i16 as i32,
                    y: (l >> 16) as i16 as i32,
                };
                if l == -1 {
                    let mut rect = RECT::default();
                    unsafe {
                        GetWindowRect(hwnd, &mut rect);
                    }
                    cursor = POINT {
                        x: (rect.left + rect.right) / 2,
                        y: rect.bottom,
                    };
                }
                let items = [
                    tr("全部暂停", "Pause all"),
                    tr("全部继续", "Resume all"),
                    tr("打开下载目录", "Open downloads folder"),
                    "",
                    tr("关闭悬浮窗", "Close floating window"),
                ];
                match popup(hwnd, &items, cursor) {
                    1 => dispatch(Command::Pause),
                    2 => dispatch(Command::Resume),
                    3 => dispatch(Command::OpenFolder),
                    // 只关闭发起菜单的悬浮窗，由主窗口同步偏好。
                    5 => unsafe {
                        PostMessageW(hwnd, WM_CLOSE, 0, 0);
                    },
                    _ => {}
                }
                return 0;
            }
            WM_NCDESTROY => unsafe {
                PRESS.set(None);
                RemoveWindowSubclass(hwnd, Some(monitor_events), 1);
            },
            _ => {}
        }
        unsafe { DefSubclassProc(hwnd, msg, w, l) }
    }

    pub fn attach_monitor(window: &Window, opacity: f32) -> Option<u8> {
        let hwnd = window_handle(window);
        if !hwnd.is_null() {
            unsafe {
                SetWindowSubclass(hwnd, Some(monitor_events), 1, 0);
            }
            shape_monitor(hwnd);
            unsafe {
                // GPUI 的 DComp 交换链支持逐像素透明。传统交换链忽略像素 alpha，
                // 只有后者需要由系统对整窗施加不透明度。
                let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                if style & WS_EX_NOREDIRECTIONBITMAP == 0 {
                    SetWindowLongW(hwnd, GWL_EXSTYLE, (style | WS_EX_LAYERED) as i32);
                    let alpha = (opacity * 255.).round() as u8;
                    if SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA) != 0 {
                        return Some(alpha);
                    }
                    SetWindowLongW(hwnd, GWL_EXSTYLE, style as i32);
                }
            }
        }
        None
    }

    // 仅一层负责透明度。原生路径量化到 8 位后再比较，静止时不会触发系统合成。
    pub fn monitor_opacity(window: &Window, last: &mut Option<u8>, opacity: f32) -> f32 {
        let Some(previous) = last else { return opacity };
        let alpha = (opacity * 255.).round() as u8;
        if *previous != alpha
            && unsafe { SetLayeredWindowAttributes(window_handle(window), 0, alpha, LWA_ALPHA) }
                != 0
        {
            *previous = alpha;
        }
        1.
    }


    unsafe extern "system" fn events(
        hwnd: HWND,
        msg: u32,
        w: WPARAM,
        l: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        match msg {
            CALLBACK => {
                match l as u32 {
                    WM_LBUTTONUP | NIN_BALLOONUSERCLICK | NIN_SELECT => show(hwnd),
                    WM_RBUTTONUP | WM_CONTEXTMENU => menu(hwnd),
                    _ => {}
                }
                return 0;
            }
            RESTORE => {
                show(hwnd);
                return 0;
            }
            WM_SHOWWINDOW | WM_SIZE => wake(),
            WM_CLOSE if BACKGROUND.get() && INSTALLED.get() => {
                unsafe {
                    ShowWindowAsync(hwnd, SW_HIDE);
                }
                return 0;
            }
            WM_NCDESTROY => {
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &info(hwnd));
                    RemoveWindowSubclass(hwnd, Some(events), 1);
                }
                INSTALLED.set(false);
            }
            _ if msg != 0 && msg == RESTART.get() => {
                let ok = install(hwnd);
                INSTALLED.set(ok);
                if !ok {
                    show(hwnd);
                }
            }
            _ => {}
        }
        unsafe { DefSubclassProc(hwnd, msg, w, l) }
    }

    pub struct Tray {
        hwnd: HWND,
        tip: String,
    }
    impl Tray {
        pub fn restore_existing() -> bool {
            let mut hwnd = ptr::null_mut();
            unsafe {
                loop {
                    hwnd = FindWindowExW(ptr::null_mut(), hwnd, w!("Zed::Window"), w!("BoltFlow"));
                    if hwnd.is_null() {
                        return false;
                    }
                    if GetPropW(hwnd, MAIN_WINDOW).is_null() {
                        let mut legacy = false;
                        EnumPropsExW(hwnd, Some(find_legacy), (&raw mut legacy) as LPARAM);
                        if !legacy {
                            continue;
                        }
                    }
                    // 把本次双击的前台激活权限交给原窗口，不重建页面或重新填入剪贴板。
                    let mut pid = 0;
                    GetWindowThreadProcessId(hwnd, &mut pid);
                    if pid != 0 {
                        AllowSetForegroundWindow(pid);
                    }
                    if PostMessageW(hwnd, RESTORE, 0, 0) != 0 {
                        return true;
                    }
                }
            }
        }
        // 首次确认页同样可被第二次双击唤回，此时不创建托盘，也不拦截关闭。
        pub fn register_main(window: &Window) -> HWND {
            let hwnd = window_handle(window);
            unsafe {
                if !hwnd.is_null() && SetWindowSubclass(hwnd, Some(events), 1, 0) != 0 {
                    SetPropW(hwnd, MAIN_WINDOW, 1usize as _);
                    return hwnd;
                }
            }
            ptr::null_mut()
        }
        pub fn new(window: &Window, signal: &std::sync::Arc<tokio::sync::Notify>) -> Self {
            WAKE.with_borrow_mut(|slot| *slot = std::sync::Arc::downgrade(signal));
            let hwnd = Self::register_main(window);
            unsafe {
                if !hwnd.is_null() {
                    RESTART.set(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()));
                    INSTALLED.set(install(hwnd));
                }
            }
            Self {
                hwnd,
                tip: String::new(),
            }
        }
        pub fn ready(&self) -> bool {
            INSTALLED.get()
        }
        pub fn visible(&self) -> bool {
            unsafe { IsWindowVisible(self.hwnd) != 0 && IsIconic(self.hwnd) == 0 }
        }
        pub fn configure(&self, background: bool, float: bool) {
            BACKGROUND.set(background);
            FLOAT.set(float);
        }
        pub fn show(&self) {
            if !self.hwnd.is_null() {
                show(self.hwnd)
            }
        }
        pub fn actions(&self) -> Vec<Command> {
            ACTIONS.take()
        }
        pub fn tooltip(&mut self, tip: String) {
            if self.tip == tip || !self.ready() {
                return;
            }
            let mut data = info(self.hwnd);
            data.uFlags = NIF_TIP;
            label(&mut data.szTip, &tip);
            if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) } != 0 {
                self.tip = tip;
            }
        }
        pub fn notify(&self, text: &str, failed: bool) -> bool {
            if !self.ready() {
                return false;
            }
            let mut data = info(self.hwnd);
            data.uFlags = NIF_INFO;
            data.dwInfoFlags = if failed { NIIF_WARNING } else { NIIF_INFO };
            label(
                &mut data.szInfoTitle,
                if failed {
                    tr("BoltFlow · 下载失败", "BoltFlow · Download failed")
                } else {
                    tr("BoltFlow · 下载完成", "BoltFlow · Download complete")
                },
            );
            label(&mut data.szInfo, text);
            unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) != 0 }
        }
    }
    impl Drop for Tray {
        fn drop(&mut self) {
            if !self.hwnd.is_null() {
                unsafe {
                    RemovePropW(self.hwnd, MAIN_WINDOW);
                    if INSTALLED.get() {
                        Shell_NotifyIconW(NIM_DELETE, &info(self.hwnd));
                    }
                    RemoveWindowSubclass(self.hwnd, Some(events), 1);
                }
                INSTALLED.set(false);
            }
        }
    }
}

#[cfg(not(windows))]
pub struct Tray;
#[cfg(not(windows))]
impl Tray {
    pub fn restore_existing() -> bool {
        false
    }
    pub fn new(_: &gpui_kit::Window, _: &std::sync::Arc<tokio::sync::Notify>) -> Self {
        Self
    }
    pub fn visible(&self) -> bool {
        true
    }
    pub fn ready(&self) -> bool {
        false
    }
    pub fn configure(&self, _: bool, _: bool) {}
    pub fn show(&self) {}
    pub fn actions(&self) -> Vec<Command> {
        Vec::new()
    }
    pub fn tooltip(&mut self, _: String) {}
    pub fn notify(&self, _: &str, _: bool) -> bool {
        false
    }
}
