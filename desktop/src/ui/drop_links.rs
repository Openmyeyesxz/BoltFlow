//! 外部拖放只交付待确认的链接。浏览器拖入的 OLE 数据与系统剪贴板相互独立。
use gpui_kit::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Component, PathBuf, Prefix},
};
use windows::{
    Win32::{
        Foundation::{HGLOBAL, HWND, POINTL, S_OK},
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, TYMED_HGLOBAL},
            DataExchange::RegisterClipboardFormatW,
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{
                CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK,
                DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, RegisterDragDrop, ReleaseStgMedium,
                RevokeDragDrop,
            },
            SystemServices::MODIFIERKEYS_FLAGS,
        },
        UI::Shell::{CFSTR_INETURLA, CFSTR_INETURLW, DragQueryFileW, HDROP},
    },
    core::{Ref, Result, implement, w},
};

fn links(text: &str) -> Option<String> {
    let valid: Vec<_> = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.chars().any(char::is_whitespace)
                && line
                    .split_once("://")
                    .is_some_and(|(_, host)| !host.starts_with('/'))
                && url::Url::parse(line).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && url.host().is_some()
                        && url.username().is_empty()
                        && url.password().is_none()
                })
        })
        .collect();
    (!valid.is_empty()).then(|| valid.join("\n"))
}

fn wide_text(data: &[u8]) -> Option<String> {
    let words: Vec<_> = data
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|&word| word != 0)
        .collect();
    String::from_utf16(&words).ok()
}

fn shortcut(data: &[u8]) -> Option<String> {
    let utf16;
    let text = if let Some(data) = data.strip_prefix(&[0xff, 0xfe]) {
        utf16 = wide_text(data)?;
        utf16.as_str()
    } else {
        std::str::from_utf8(data)
            .ok()?
            .trim_start_matches('\u{feff}')
    };
    let mut in_shortcut = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_shortcut = line.eq_ignore_ascii_case("[InternetShortcut]");
        } else if in_shortcut
            && let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("URL")
        {
            return links(value);
        }
    }
    None
}

thread_local! {
    static PENDING: RefCell<VecDeque<String>> = const { RefCell::new(VecDeque::new()) };
}

pub(super) fn take() -> Option<String> {
    PENDING.with_borrow_mut(VecDeque::pop_front)
}

pub(super) fn attach(window: &Window) {
    let Ok(RawWindowHandle::Win32(handle)) =
        HasWindowHandle::window_handle(window).map(|handle| handle.as_raw())
    else {
        return;
    };
    let hwnd = HWND(handle.hwnd.get() as _);
    // GPUI 0.3 的 Windows 外部拖放仅识别文件路径。接管这一个窗口的 OLE
    // 投递，不拦截 GPUI 自己的鼠标拖动。注册持有 COM 引用，GPUI 销毁
    // 窗口时用 RevokeDragDrop 释放。目标不反向持有窗口和应用视图。
    unsafe {
        let target: IDropTarget = LinkTarget {
            formats: [
                (CF_HDROP.0, Payload::Files),
                (
                    RegisterClipboardFormatW(w!("text/uri-list")) as u16,
                    Payload::Text,
                ),
                (
                    RegisterClipboardFormatW(CFSTR_INETURLW) as u16,
                    Payload::Wide,
                ),
                (CF_UNICODETEXT.0, Payload::Wide),
                (
                    RegisterClipboardFormatW(CFSTR_INETURLA) as u16,
                    Payload::Text,
                ),
            ],
            accepts: Cell::new(false),
        }
        .into();
        if RevokeDragDrop(hwnd).is_ok()
            && let Err(error) = RegisterDragDrop(hwnd, &target)
        {
            eprintln!("BoltFlow drag and drop: {error}");
        }
    }
}

fn shortcuts(drop: HDROP) -> Option<String> {
    let count = unsafe { DragQueryFileW(drop, u32::MAX, None) };
    let mut urls = Vec::new();
    for i in 0..count {
        let len = unsafe { DragQueryFileW(drop, i, None) };
        let mut name = vec![0u16; len as usize + 1];
        let n = unsafe { DragQueryFileW(drop, i, Some(&mut name)) };
        let path = PathBuf::from(OsString::from_wide(&name[..n as usize]));
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("url"))
        {
            continue;
        }
        // .url 只按本地文本解析；不访问 UNC 路径，不执行文件及图标引用。
        if let Some(Component::Prefix(prefix)) = path.components().next()
            && matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            && let Ok(data) = std::fs::read(&path)
            && let Some(url) = shortcut(&data)
        {
            urls.push(url);
        }
    }
    (!urls.is_empty()).then(|| urls.join("\n"))
}

struct Medium(STGMEDIUM);
impl Drop for Medium {
    fn drop(&mut self) {
        // 即使数据无效或提前返回，也把介质交还给数据提供方。
        unsafe { ReleaseStgMedium(&mut self.0) };
    }
}

fn read_text(handle: HGLOBAL, wide: bool) -> Option<String> {
    unsafe {
        let len = GlobalSize(handle);
        let ptr = GlobalLock(handle).cast::<u8>();
        if ptr.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(ptr, len);
        let text = if wide {
            wide_text(bytes)
        } else {
            let bytes = bytes.split(|&b| b == 0).next().unwrap_or_default();
            std::str::from_utf8(bytes).ok().map(str::to_owned)
        };
        let _ = GlobalUnlock(handle);
        text
    }
}

fn format(id: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: id,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    }
}

#[derive(Clone, Copy)]
enum Payload {
    Files,
    Wide,
    Text,
}

#[implement(IDropTarget)]
struct LinkTarget {
    formats: [(u16, Payload); 5],
    accepts: Cell<bool>,
}

impl LinkTarget {
    fn extract(&self, data: &IDataObject) -> Option<String> {
        self.formats
            .iter()
            .copied()
            .filter(|(id, _)| *id != 0)
            .find_map(|(id, payload)| {
                let medium = Medium(unsafe { data.GetData(&format(id)) }.ok()?);
                if medium.0.tymed != TYMED_HGLOBAL.0 as u32 {
                    return None;
                }
                let handle = unsafe { medium.0.u.hGlobal };
                if handle.is_invalid() {
                    return None;
                }
                match payload {
                    Payload::Files => shortcuts(HDROP(handle.0)),
                    Payload::Text | Payload::Wide => {
                        links(&read_text(handle, matches!(payload, Payload::Wide))?)
                    }
                }
            })
    }
}

// 拖放只复制链接，不允许从源程序剪切或移动任何内容。
fn effect(allowed: DROPEFFECT, accepts: bool) -> DROPEFFECT {
    if accepts && allowed.contains(DROPEFFECT_COPY) {
        DROPEFFECT_COPY
    } else if accepts && allowed.contains(DROPEFFECT_LINK) {
        DROPEFFECT_LINK
    } else {
        DROPEFFECT_NONE
    }
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for LinkTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        out: *mut DROPEFFECT,
    ) -> Result<()> {
        let data = data.ok()?;
        let accepts = self
            .formats
            .iter()
            .any(|&(id, _)| id != 0 && unsafe { data.QueryGetData(&format(id)) } == S_OK);
        self.accepts.set(accepts);
        unsafe { *out = effect(*out, accepts) };
        Ok(())
    }
    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, out: *mut DROPEFFECT) -> Result<()> {
        unsafe { *out = effect(*out, self.accepts.get()) };
        Ok(())
    }
    fn DragLeave(&self) -> Result<()> {
        self.accepts.set(false);
        Ok(())
    }
    fn Drop(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        out: *mut DROPEFFECT,
    ) -> Result<()> {
        let accepted = effect(unsafe { *out }, self.accepts.replace(false));
        unsafe { *out = DROPEFFECT_NONE };
        if accepted != DROPEFFECT_NONE
            && let Some(text) = self.extract(data.ok()?)
        {
            PENDING.with_borrow_mut(|items| items.push_back(text));
            crate::tray::wake();
            unsafe { *out = accepted };
        }
        Ok(())
    }
}
