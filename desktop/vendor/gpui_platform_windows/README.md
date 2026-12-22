# Windows 电源通知

本目录保留 [GPUI Windows 0.3.0](https://github.com/zed-industries/gpui/tree/531fd5df2f7fb9c6f8406f885c5254dfa5755ba9/crates/gpui_platform_windows) 发布包的源码、Cargo 清单和 [Apache-2.0 许可](LICENSE-APACHE)。桌面端用 Cargo 的本地补丁机制选用此版本。

本源码包省略了上游仅供测试的代码块。运行时改动位于 `src/platform.rs` 的 `on_system_wake`。系统明确支持 S3 且未启用现代待机时，使用顶层平台窗口收到的 [WM_POWERBROADCAST](https://learn.microsoft.com/en-us/windows/win32/power/wm-powerbroadcast) 消息，避免再次订阅并在退出时注销。窗口仍处理挂起与[自动恢复](https://learn.microsoft.com/en-us/windows/win32/power/pbt-apmresumeautomatic)事件。现代待机、其他类型和查询失败保留上游注册与注销流程。节电状态通知保持独立。
