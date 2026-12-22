//! 以实际写入目录所在卷和调用者配额为准。稀疏文件的逻辑长度不代表实际占用。
use crate::{local_format, locale::tr};
use anyhow::{Context, Result, ensure};
use std::{fs::File, io, path::Path};

#[cfg(windows)]
fn available(directory: &Path) -> io::Result<u64> {
    use std::{os::windows::ffi::OsStrExt, ptr::null_mut};
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path: Vec<_> = directory.as_os_str().encode_wide().chain([0]).collect();
    let mut bytes = 0;
    // 按调用者可用字节数计算，排除其他用户可用的空间。
    if unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut bytes, null_mut(), null_mut()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes)
}

#[cfg(windows)]
fn allocated(file: &File) -> io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
    };
    let mut info = FILE_STANDARD_INFO::default();
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&raw mut info).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info.AllocationSize.max(0) as u64)
}

#[cfg(unix)]
fn available(directory: &Path) -> io::Result<u64> {
    let volume = rustix::fs::statvfs(directory)?;
    Ok(volume.f_bavail.saturating_mul(volume.f_frsize))
}

#[cfg(unix)]
fn allocated(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.blocks().saturating_mul(512))
}

pub(crate) fn check(directory: &Path, size: u64, existing: Option<&File>) -> Result<()> {
    let reserved = existing.map(allocated).transpose()?.unwrap_or_default();
    let needed = size.saturating_sub(reserved);
    if needed == 0 {
        return Ok(());
    }
    let free = available(directory).context(tr(
        "无法读取磁盘可用空间",
        "Cannot read available disk space",
    ))?;
    ensure!(
        free >= needed,
        anyhow::Error::new(crate::Issue::DiskFull).context(local_format!(
            "磁盘空间不足，需要 {} MiB，可用 {} MiB",
            "Not enough disk space. Need {} MiB, {} MiB available.",
            needed.div_ceil(1024 * 1024),
            free / (1024 * 1024)
        ))
    );
    Ok(())
}
