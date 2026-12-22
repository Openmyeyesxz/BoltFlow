//! 常见下载失败保留结构化原因。切换界面语言时重新生成提示，原始诊断仍由任务日志保存。
use crate::locale::tr;
use serde::{Deserialize, Serialize};
use std::{fmt, io::ErrorKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Issue {
    Http(u16),
    WebPage,
    Offline,
    Timeout,
    DiskFull,
    Permission,
    Exists,
    Version,
}

impl Issue {
    pub fn from_error(error: &anyhow::Error) -> Option<Self> {
        if let Some(issue) = error.downcast_ref::<Self>() {
            return Some(*issue);
        }
        if let Some(status) = crate::http::busy_status(error) {
            return Some(Self::Http(status));
        }
        if let Some(e) = error.downcast_ref::<reqwest::Error>() {
            if e.is_timeout() {
                return Some(Self::Timeout);
            }
            return crate::is_network_interruption(error).then_some(Self::Offline);
        }
        let io = error
            .chain()
            .find_map(|e| e.downcast_ref::<std::io::Error>())?;
        match io.kind() {
            ErrorKind::StorageFull | ErrorKind::QuotaExceeded => Some(Self::DiskFull),
            ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => Some(Self::Permission),
            ErrorKind::AlreadyExists => Some(Self::Exists),
            _ => None,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Http(code) => return format!("HTTP {code}"),
            Self::WebPage => tr("返回网页", "Web page"),
            Self::Offline => tr("连接中断", "Disconnected"),
            Self::Timeout => tr("连接超时", "Timeout"),
            Self::DiskFull => tr("空间不足", "Disk full"),
            Self::Permission => tr("无法写入", "Write denied"),
            Self::Exists => tr("文件已存在", "File exists"),
            Self::Version => tr("文件有变更", "File changed"),
        }
        .into()
    }

    pub fn guidance(self) -> &'static str {
        match self {
            Self::Http(401 | 403) => tr("检查访问权限或更新链接", "Check access or update the URL"),
            Self::Http(404 | 410) => tr("未找到文件，请更新链接", "File not found. Update the URL"),
            Self::Http(408 | 504) | Self::Timeout => {
                tr("检查网络后重试", "Check your connection and retry")
            }
            Self::Http(429) => tr("请求过多，请稍后重试", "Too many requests. Retry later"),
            Self::Http(500..=599) => {
                tr("服务器繁忙，请稍后重试", "Server unavailable. Retry later")
            }
            Self::Http(_) => tr("检查下载链接后重试", "Check the URL and retry"),
            Self::WebPage => tr("请使用文件直链", "Use a direct file URL"),
            Self::Offline => tr("网络恢复后重试", "Retry when back online"),
            Self::DiskFull => tr("释放磁盘空间后重试", "Free up disk space and retry"),
            Self::Permission => tr("检查下载目录的写入权限", "Check folder permissions"),
            Self::Exists => tr("移开同名文件后重试", "Move the existing file and retry"),
            Self::Version => tr(
                "原断点已保留，请核对文件或另存",
                "Progress kept. Check the file or save a copy",
            ),
        }
    }
}

impl fmt::Display for Issue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} · {}", self.label(), self.guidance())
    }
}
impl std::error::Error for Issue {}
