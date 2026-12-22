//! Windows 当前用户的登录启动设置。只在用户保存开关变更时修改 BoltFlow 这一项。
#![cfg(windows)]

use anyhow::{Context, Result, bail, ensure};
use boltflow::locale::tr;
use std::{env, io, mem::size_of_val, os::windows::ffi::OsStrExt, path::Path, ptr};
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, ERROR_UNSUPPORTED_TYPE,
        },
        System::Registry::{
            HKEY_CURRENT_USER, REG_SZ, RRF_NOEXPAND, RRF_RT_REG_SZ, RegDeleteKeyValueW,
            RegGetValueW, RegSetKeyValueW,
        },
    },
    core::{PCWSTR, w},
};

const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const NAME: PCWSTR = w!("BoltFlow");
// Run 项的命令行上限包括两侧引号，不包括 REG_SZ 的结尾空字符。
// https://learn.microsoft.com/windows/win32/setupapi/run-and-runonce-registry-keys
const MAX_COMMAND: usize = 260;

fn command(path: &Path) -> Result<Vec<u16>> {
    let mut text = vec![b'"' as u16];
    text.extend(path.as_os_str().encode_wide());
    text.push(b'"' as u16);
    ensure!(
        text.len() <= MAX_COMMAND,
        tr(
            "程序路径过长，请将 BoltFlow 移至较短的路径后再开启登录启动。",
            "Move BoltFlow to a shorter path before enabling startup.",
        )
    );
    text.push(0);
    Ok(text)
}

// 便携版可在同一台电脑上保留多份。其他路径或带额外参数的启动命令不属于当前副本。
fn registration(code: u32, bytes: u32, data: &[u16], expected: &[u16]) -> Result<bool> {
    match code {
        ERROR_FILE_NOT_FOUND => Ok(false),
        ERROR_SUCCESS if bytes as usize == size_of_val(expected) && data.starts_with(expected) => {
            Ok(true)
        }
        ERROR_SUCCESS | ERROR_MORE_DATA | ERROR_UNSUPPORTED_TYPE => bail!(tr(
            "已有其他 BoltFlow 启动项，请先在原副本中关闭。",
            "A different BoltFlow startup entry exists. Turn it off in the original copy first.",
        )),
        _ => Err(io::Error::from_raw_os_error(code as i32)).context(tr(
            "无法读取登录启动设置",
            "Could not read the startup setting",
        )),
    }
}

fn registered(expected: &[u16]) -> Result<bool> {
    let mut data = [0u16; MAX_COMMAND + 1];
    let mut bytes = size_of_val(&data) as u32;
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN,
            NAME,
            RRF_RT_REG_SZ | RRF_NOEXPAND,
            ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    registration(code, bytes, &data, expected)
}

pub fn enabled() -> Result<bool> {
    registered(&command(&env::current_exe()?)?)
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    let text = command(&env::current_exe()?)?;
    // 重新读取，防止设置页打开期间另一份程序更改了该项。
    if registered(&text)? == enabled {
        return Ok(());
    }
    let code = unsafe {
        if enabled {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN,
                NAME,
                REG_SZ,
                text.as_ptr().cast(),
                size_of_val(text.as_slice()) as u32,
            )
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN, NAME)
        }
    };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code as i32)).context(tr(
            "无法保存登录启动设置",
            "Could not save the startup setting",
        ));
    }
    Ok(())
}
