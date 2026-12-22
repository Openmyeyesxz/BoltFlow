//! 与下载列表和自动目录共用的六类文件。只匹配文件名的最后一个扩展名。
use anyhow::{Result, ensure};
use boltflow::locale::tr;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Category {
    Video,
    Audio,
    Archive,
    Document,
    App,
    Other,
}

impl Category {
    pub const ALL: [Self; 6] = [
        Self::Video,
        Self::Audio,
        Self::Archive,
        Self::Document,
        Self::App,
        Self::Other,
    ];

    pub fn of(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match ext.as_str() {
            "mp4" | "mkv" | "webm" | "avi" | "mov" | "m4v" | "ts" | "flv" | "wmv" => Self::Video,
            "mp3" | "flac" | "wav" | "m4a" | "aac" | "ogg" | "opus" | "wma" => Self::Audio,
            "zip" | "7z" | "rar" | "tar" | "gz" | "bz2" | "xz" | "tgz" | "zst" => Self::Archive,
            "pdf" | "txt" | "md" | "doc" | "docx" | "rtf" | "xls" | "xlsx" | "ppt" | "pptx"
            | "csv" | "tsv" | "epub" => Self::Document,
            "exe" | "msi" | "msix" | "appx" | "dmg" | "pkg" | "apk" | "deb" | "rpm" => Self::App,
            _ => Self::Other,
        }
    }
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Video => ("视频", "Video"),
            Self::Audio => ("音频", "Audio"),
            Self::Archive => ("压缩包", "Archives"),
            Self::Document => ("文档", "Documents"),
            Self::App => ("应用程序", "Apps"),
            Self::Other => ("其他", "Other"),
        }
    }
    pub fn label(self) -> &'static str {
        let (zh, en) = self.names();
        tr(zh, en)
    }
}

pub fn destination(folder: &Path, name: &str, categorize: bool) -> PathBuf {
    if categorize {
        // 磁盘路径与界面语言无关。沿用已有英文目录，新分类或中英文目录并存时固定使用中文。
        let (zh, en) = Category::of(Path::new(name)).names();
        let category = if !folder.join(zh).is_dir() && folder.join(en).is_dir() {
            en
        } else {
            zh
        };
        folder.join(category).join(name)
    } else {
        folder.join(name)
    }
}

/// 重新下载时另建任务，避开已有文件、未完成任务和暂时不在列表里的断点。
pub fn copy_path(original: &Path, reserved: impl Fn(&Path) -> bool) -> Result<PathBuf> {
    Ok(copy_path_from(original, 1, reserved)?.0)
}

/// 同批任务可从上次返回的下一序号继续查找。每个新候选仍要检查磁盘及断点。
pub fn copy_path_from(
    original: &Path,
    first: u32,
    reserved: impl Fn(&Path) -> bool,
) -> Result<(PathBuf, u32)> {
    let stem = original.file_stem().unwrap_or_default().to_string_lossy();
    ensure!(
        !stem.is_empty(),
        tr("缺少原文件名", "Missing original file name")
    );
    let extension = original
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    for i in first.. {
        let candidate = original.with_file_name(format!("{stem} ({i}){extension}"));
        if !reserved(&candidate)
            && !candidate.try_exists()?
            && !boltflow::partial_path(&candidate)?.try_exists()?
        {
            return Ok((candidate, i + 1));
        }
    }
    unreachable!()
}
