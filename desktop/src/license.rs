//! 许可文本直接来自随包文件，首次确认发生在读取队列和剪贴板之前。
use anyhow::{Context, Result};
use std::{fs, path::PathBuf};

const LICENSE: &str = include_str!("../../LICENSE");
const VERSION: &str = "1.0";

pub fn text(english: bool) -> &'static str {
    let at = LICENSE
        .find("BoltFlow Personal Non-Commercial License")
        .unwrap_or(0);
    if english || at == 0 {
        LICENSE[at..].trim()
    } else {
        LICENSE[..at].trim()
    }
}

#[derive(Clone)]
pub struct Pending {
    marker: PathBuf,
    pub english: bool,
    pub switched: bool,
}

impl Pending {
    pub fn current() -> Result<Option<Self>> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
            let path =
                PathBuf::from(std::env::var_os("LOCALAPPDATA").context("无法定位本地用户目录")?)
                    .join("BoltFlow")
                    .join(format!("license-{VERSION}.accepted"));
            if fs::read_to_string(&path).is_ok_and(|s| s == VERSION) {
                return Ok(None);
            }
            // 首次展示跟随系统语言，允许在读取下载设置前切换。
            let english = unsafe { GetUserDefaultUILanguage() } & 0x3ff != 4;
            Ok(Some(Self {
                marker: path,
                english,
                switched: false,
            }))
        }
        #[cfg(not(windows))]
        Ok(None)
    }

    pub fn accept(&self) -> Result<()> {
        let dir = self.marker.parent().context("Missing local user folder")?;
        fs::create_dir_all(dir)?;
        fs::write(&self.marker, VERSION)?;
        Ok(())
    }
}
