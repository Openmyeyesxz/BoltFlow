//! Windows 登录会话内只运行一个桌面端。另保留数据目录锁，防止跨会话同时写历史。
use anyhow::{Context, Result};
use std::{
    fs::{self, File, TryLockError},
    path::Path,
    time::{Duration, Instant},
};

#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::{
        Win32::{
            Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT},
            System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
        },
        core::w,
    };

    pub struct Session(OwnedHandle);

    impl Drop for Session {
        fn drop(&mut self) {
            // 与获取互斥体的主线程相同，释放后由 OwnedHandle 关闭句柄。
            unsafe {
                ReleaseMutex(self.0.as_raw_handle());
            }
        }
    }

    pub fn session() -> Result<Option<Session>> {
        // Local 限定当前 Windows 会话，标识不随路径、文件名或界面语言变化。
        let raw = unsafe { CreateMutexW(std::ptr::null(), 0, w!("Local\\BoltFlow.Desktop")) };
        if raw.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut timeout = 0;
        loop {
            match unsafe { WaitForSingleObject(handle.as_raw_handle(), timeout) } {
                WAIT_OBJECT_0 | WAIT_ABANDONED => {
                    let owner = Session(handle);
                    // 旧版按目录加锁，升级前已打开的窗口也应原样唤回。
                    return Ok((!crate::tray::Tray::restore_existing()).then_some(owner));
                }
                WAIT_TIMEOUT => {
                    // 首窗可能仍在创建。若原实例正在退出，等它完成写盘后再接手。
                    if crate::tray::Tray::restore_existing() || Instant::now() >= deadline {
                        return Ok(None);
                    }
                    timeout = 50;
                }
                _ => return Err(std::io::Error::last_os_error().into()),
            }
        }
    }
}

#[cfg(windows)]
pub use windows::session;

pub fn acquire(history: &Path) -> Result<Option<File>> {
    let dir = history.parent().context("无法定位 BoltFlow 数据目录")?;
    fs::create_dir_all(dir)?;
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("instance.lock"))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match lock.try_lock() {
            // 文件保留在数据目录，进程正常或异常退出后系统都会释放独占锁。
            Ok(()) => return Ok(Some(lock)),
            Err(TryLockError::Error(error)) => return Err(error.into()),
            Err(TryLockError::WouldBlock) => {
                // 首窗尚未注册时短暂等待。若上一实例正在退出，只能在其释放锁后接手。
                if crate::tray::Tray::restore_existing() || Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}
