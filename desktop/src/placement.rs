//! 窗口按显示器的可用工作区记忆位置，尺寸使用逻辑像素。
use gpui_kit::{App, Bounds, DisplayId, Pixels, Window, WindowBounds, point, px, size};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct WindowPositions {
    pub main: Option<Placement>,
    pub monitor: Option<Placement>,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
pub struct Placement {
    display: [u8; 16],
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    maximized: bool,
}

/// 记录窗口在可移动距离中的占比，贴右或下边缘时换分辨率仍会靠边。
fn fraction(offset: Pixels, travel: Pixels) -> f32 {
    if travel <= px(0.) {
        0.
    } else {
        (offset.as_f32() / travel.as_f32()).clamp(0., 1.)
    }
}

impl Placement {
    pub fn capture(window: &Window, cx: &App) -> Option<Self> {
        if !window.is_visible() || window.is_fullscreen() {
            return None;
        }
        let display = window.display(cx)?;
        let area = display.visible_bounds();
        // 使用正常窗口的还原尺寸，最小化时不把系统的隐藏坐标写回。
        let bounds = window.window_bounds();
        let rect = bounds.get_bounds();
        Some(Self {
            display: *display.uuid().ok()?.as_bytes(),
            x: fraction(rect.left() - area.left(), area.size.width - rect.size.width),
            y: fraction(rect.top() - area.top(), area.size.height - rect.size.height),
            width: rect.size.width.as_f32(),
            height: rect.size.height.as_f32(),
            maximized: matches!(bounds, WindowBounds::Maximized(_)),
        })
    }
}

fn restore(
    saved: Option<Placement>,
    capsule: Option<(f32, f32)>,
    cx: &App,
) -> (WindowBounds, Option<DisplayId>) {
    let matched = saved.and_then(|p| {
        cx.displays()
            .into_iter()
            .find(|d| d.uuid().ok().is_some_and(|id| id.as_bytes() == &p.display))
    });
    // 外接屏拔掉后回主屏，避免把原屏幕的全局坐标直接用于另一块屏幕。
    let original_display = matched.is_some();
    let display = matched.or_else(|| cx.primary_display());
    let area = display
        .as_ref()
        .map(|d| d.visible_bounds())
        .unwrap_or_else(|| Bounds::new(point(px(0.), px(0.)), size(px(1000.), px(654.))));
    let bounds = fit(area, saved, capsule, original_display);
    (bounds, display.map(|d| d.id()))
}

fn fit(
    area: Bounds<Pixels>,
    saved: Option<Placement>,
    capsule: Option<(f32, f32)>,
    original_display: bool,
) -> WindowBounds {
    let (width, height) = capsule.unwrap_or_else(|| {
        saved.map_or((1000., 654.), |p| (p.width.max(800.), p.height.max(510.)))
    });
    let dimensions = size(
        px(width).min(area.size.width),
        px(height).min(area.size.height),
    );
    let dx = area.size.width - dimensions.width;
    let dy = area.size.height - dimensions.height;
    let offset = match saved.filter(|_| original_display) {
        Some(p) => point(dx * p.x.clamp(0., 1.), dy * p.y.clamp(0., 1.)),
        None if capsule.is_some() => point((dx - px(36.)).max(px(0.)), dy.min(px(100.))),
        None => point(dx / 2., dy / 2.),
    };
    let rect = Bounds::new(area.origin + offset, dimensions);
    if capsule.is_none() && saved.is_some_and(|p| p.maximized) {
        WindowBounds::Maximized(rect)
    } else {
        WindowBounds::Windowed(rect)
    }
}

impl WindowPositions {
    pub fn main_window(self, cx: &App) -> (WindowBounds, Option<DisplayId>) {
        restore(self.main, None, cx)
    }

    pub fn floating_window(
        self,
        width: f32,
        height: f32,
        cx: &App,
    ) -> (WindowBounds, Option<DisplayId>) {
        restore(self.monitor, Some((width, height)), cx)
    }
}

// 原生拖动结束时才吸附，跨屏拖动期间保持鼠标自由。
#[cfg(windows)]
pub(crate) const DRAG_END: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x514;

#[cfg(windows)]
pub fn set_snap(window: &Window, enabled: bool) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::UI::Shell::{RemoveWindowSubclass, SetWindowSubclass};
    if let Ok(RawWindowHandle::Win32(raw)) =
        HasWindowHandle::window_handle(window).map(|h| h.as_raw())
    {
        let hwnd = raw.hwnd.get() as _;
        unsafe {
            if enabled {
                SetWindowSubclass(hwnd, Some(on_move), 2, 0);
            } else {
                RemoveWindowSubclass(hwnd, Some(on_move), 2);
            }
        }
    }
}

#[cfg(any(windows, test))]
fn snap_delta(start: i32, end: i32, low: i32, high: i32, distance: i32) -> i32 {
    if start - low <= distance {
        low - start
    } else if high - end <= distance {
        high - end
    } else {
        0
    }
}

#[cfg(windows)]
unsafe extern "system" fn on_move(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    w: usize,
    l: isize,
    _: usize,
    _: usize,
) -> isize {
    use windows_sys::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::{
            ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO,
            MonitorFromWindow,
        },
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass},
            WindowsAndMessaging::*,
        },
    };
    unsafe {
        if msg == WM_EXITSIZEMOVE || msg == DRAG_END {
            let mut monitor = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let mut frame = RECT::default();
            let mut client = RECT::default();
            let mut origin = POINT::default();
            let display = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if GetMonitorInfoW(display, &mut monitor) != 0
                && GetWindowRect(hwnd, &mut frame) != 0
                && GetClientRect(hwnd, &mut client) != 0
                && ClientToScreen(hwnd, &mut origin) != 0
            {
                // 客户区高度的四分之一约为 12 个逻辑像素，同时排除窗口的隐形边框。
                let radius = client.bottom / 4;
                let work = monitor.rcWork;
                let dx = snap_delta(
                    origin.x,
                    origin.x + client.right,
                    work.left,
                    work.right,
                    radius,
                );
                let dy = snap_delta(
                    origin.y,
                    origin.y + client.bottom,
                    work.top,
                    work.bottom,
                    radius,
                );
                if dx != 0 || dy != 0 {
                    SetWindowPos(
                        hwnd,
                        std::ptr::null_mut(),
                        frame.left + dx,
                        frame.top + dy,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        } else if msg == WM_NCDESTROY {
            RemoveWindowSubclass(hwnd, Some(on_move), 2);
        }
        DefSubclassProc(hwnd, msg, w, l)
    }
}
