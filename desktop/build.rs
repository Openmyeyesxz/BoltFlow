//! Windows 版本资源跟随桌面包版本，GPUI 使用编号 1 的多分辨率图标。
use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=../LICENSE");
    // 版本资源和“关于”页均从随包许可读取署名。
    let copyright = include_str!("../LICENSE")
        .lines()
        .find(|line| line.starts_with("Copyright "))
        .expect("LICENSE 缺少版权声明");
    println!("cargo:rustc-env=BOLTFLOW_COPYRIGHT={copyright}");
    if env::var("CARGO_CFG_TARGET_OS").unwrap() != "windows" {
        return;
    }
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=assets/boltflow.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");
    let dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    // 固定版本字段用四段整数，资源管理器显示的文本保留 Cargo 的完整版本。
    let version = format!(
        "#define BOLTFLOW_VERSION_NUMBER {},{},{},0\n#define BOLTFLOW_VERSION_TEXT \"{}\\0\"\n#define BOLTFLOW_COPYRIGHT L\"{}\\0\"\n",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH"),
        env!("CARGO_PKG_VERSION"),
        copyright.replace('©', "\\x00a9"),
    );
    fs::write(dir.join("boltflow-version.h"), version).expect("无法写入 Windows 版本信息");
    let output = dir.join("app.res");
    let status = Command::new("rc.exe")
        .args(["/nologo", "/i"])
        .arg(&dir)
        .arg("/fo")
        .arg(&output)
        .arg("assets/app.rc")
        .status()
        .expect("需要 Windows SDK 资源编译器 rc.exe");
    assert!(status.success(), "无法编译图标及版本资源");
    println!("cargo:rustc-link-arg-bins={}", output.display());
}
