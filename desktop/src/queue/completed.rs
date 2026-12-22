//! 确认时记住成品的身份。撤销期内被替换或修改的文件不能沿用删除授权。
use anyhow::{Result, ensure};
use boltflow::locale::tr;
use serde::{Deserialize, Serialize};
use std::{fs, io::ErrorKind, path::Path, time::SystemTime};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CompletedFile {
    size: u64,
    modified: SystemTime,
    volume: u64,
    index: u64,
}

impl CompletedFile {
    pub(super) fn capture(path: &Path) -> Result<Option<Self>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        ensure!(
            meta.is_file(),
            tr("只能删除普通文件", "Only regular files can be deleted")
        );
        #[cfg(windows)]
        let (volume, index) = {
            use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
            };
            // 仅查询文件信息，不读取下载内容。
            let file = fs::File::options().access_mode(0).open(path)?;
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            (
                u64::from(info.dwVolumeSerialNumber),
                u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
            )
        };
        #[cfg(unix)]
        let (volume, index) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        Ok(Some(Self {
            size: meta.len(),
            modified: meta.modified()?,
            volume,
            index,
        }))
    }

    pub(super) fn matches_length(&self, size: u64) -> bool {
        self.size == size
    }

    pub(super) fn delete_if_unchanged(&self, path: &Path) -> Result<()> {
        let Some(current) = Self::capture(path)? else {
            return Ok(());
        };
        ensure!(self == &current, tr("文件已改变", "File has changed"));
        fs::remove_file(path)?;
        Ok(())
    }
}
