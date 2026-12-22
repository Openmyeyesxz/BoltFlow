//! 桌面端主窗口、托盘和后台任务共享同一种显示语言。命令行默认中文。
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

static ENGLISH: AtomicBool = AtomicBool::new(false);

pub fn set_english(english: bool) {
    ENGLISH.store(english, Relaxed);
}

pub fn english() -> bool {
    ENGLISH.load(Relaxed)
}

pub fn tr(zh: &'static str, en: &'static str) -> &'static str {
    if english() { en } else { zh }
}

// 两种格式均由 Rust 编译器检查占位符，仅为当前语言生成字符串。
#[macro_export]
macro_rules! local_format {
    ($zh:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        if $crate::locale::english() {
            format!($en $(, $arg)*)
        } else {
            format!($zh $(, $arg)*)
        }
    };
}
