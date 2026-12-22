<div align="center">
  <p><a href="README.md">English</a> · <strong>简体中文</strong></p>
  <img src="desktop/assets/boltflow.svg" width="108" height="108" alt="BoltFlow 闪电图标" />
  <h1>BoltFlow</h1>
  <p><strong>轻量、安静的下载管理器</strong></p>
  <p>Windows 原生桌面端　·　Linux 命令行　·　Rust</p>
  <p>
    <a href="#speed">下载用时</a> ·
    <a href="#windows">Windows</a> ·
    <a href="#linux">Linux</a> ·
    <a href="#resume">断点续传</a> ·
    <a href="#build">从源码构建</a> ·
    <a href="#license">许可</a>
  </p>
</div>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/home-dark.png" />
    <img src="docs/images/home-light.png" alt="BoltFlow 英文首页，两个任务正在下载，一个文件已完成" width="820" />
  </picture>
</p>

粘贴链接，按下 <kbd>Enter</kbd>。首页最多显示三条任务，展开列表即可调整顺序、查看分块或更新失效的链接。离开桌面后，下载仍可在托盘里继续。

| 功能 | Windows 桌面端 | Linux `bf` |
| --- | --- | --- |
| HTTP、HTTPS 直链 | 多连接、动态分段 | 多连接、动态分段 |
| 断点续传 | 暂停、继续、断网重连 | 自动复用有效断点、`-c` 继续 |
| 批量下载 | 粘贴多行、导入 TXT 或 CSV | TXT、CSV、TSV，按顺序去重 |
| 速度控制 | 全局和单任务限速 | `-l` 限速，运行中可调整 |
| M3U8 点播 | 保存为 TS 文件 | 保存为 TS 文件 |

<a id="speed"></a>
## 单次下载用时（3.08 GiB）

![BoltFlow 默认 4 连接用时 9 分 40.4 秒，Microsoft Edge 用时 18 分 17.5 秒](docs/images/download-speed.png)

<a id="windows"></a>
## Windows 桌面端

将 x64 便携包完整解压到可写目录，保留同目录的运行库 DLL，打开 `BoltFlow.exe`。首次启动可在本地阅读中英文许可。选择「同意并继续」后，程序只在当前用户的本地应用数据目录记录许可版本，不上传确认信息。可在「设置 → 关于」随时重读。

程序使用系统字体。在「下载设置 → 桌面」中可切换简体中文和英文，外观可选浅色、深色或跟随系统。

- **快速下载**　可自动填入剪贴板里的单条链接。点击输入框左侧的图标，查看服务器返回的文件名、大小和续传能力。
- **连接模式**　默认固定 4 路。在「下载设置 → 常规」或新建下载的「传输设置」中选择「智能调节」，可让分段下载根据网速和服务器响应调整并发。连接上限设为 8 时从 4 路起步，增加连接没有明显收益就会回退。
- **管理队列**　点击首页下方的省略号进入任务列表。拖动等待中的任务调整顺序，点开详情可查看分块、修改连接数和限速。
- **后台运行**　默认关闭主窗口后留在托盘。可选用桌面悬浮窗查看速度，拖动图标移动，单击图标唤回主窗口，右键菜单可以关闭悬浮窗。

<details>
<summary>常用快捷键</summary>

| 快捷键 | 操作 |
| --- | --- |
| <kbd>Ctrl</kbd> + <kbd>N</kbd> | 新建下载 |
| <kbd>Ctrl</kbd> + <kbd>B</kbd> | 批量下载 |
| <kbd>Ctrl</kbd> + <kbd>F</kbd> | 搜索任务 |
| <kbd>Ctrl</kbd> + <kbd>A</kbd> | 在列表中选择全部筛选结果 |
| <kbd>Space</kbd> | 暂停或继续所选任务 |
| <kbd>Delete</kbd> | 打开移除确认 |
| <kbd>Esc</kbd> | 取消选择或返回 |

</details>

<a id="linux"></a>
## Linux 命令行

在 Linux x86_64 上解压后即可运行 `./bf`。若要从任意目录调用 `bf`，可安装到用户命令目录。

```bash
tar -xzf bf-v1.0-linux-x86_64.tar.gz
mkdir -p "$HOME/.local/bin"
install -m 755 bf "$HOME/.local/bin/bf"
export PATH="$HOME/.local/bin:$PATH"
bf --help
```

将下方的示例地址换成实际链接。链接包含查询参数时请保留单引号。

```bash
# 下载到当前目录，自动取文件名
bf 'https://example.org/file.zip'

# 从有效断点继续，最多 8 路连接，限速 4 MiB/s
bf -c -n 8 -l 4096 'https://example.org/file.zip'

# 智能调节，最多 8 路
bf -r -n 8 'https://example.org/file.zip'

# 读取清单，保存到指定目录
bf -i links.txt -d downloads
bf links.csv
bf links.tsv
```

按 <kbd>Ctrl</kbd> + <kbd>C</kbd> 或输入 `pause` 暂停。再次执行原命令即可继续。输入 `limit 0` 取消限速，输入 `connections 4` 调整连接数。

清单使用 UTF-8 编码。TXT 建议每行放一条链接，CSV 和 TSV 可以带表头。程序从左到右提取每一行的链接，去重后顺序下载。同名任务按出现顺序编号。批量模式和 `-c` 会按名称跳过已有文件，不会核验它们的内容，重跑清单时请保持顺序和目录不变。

<a id="resume"></a>
## 断点续传与文件保留

- 直链续传取决于服务器提供的资源版本和范围请求支持。已确认的分块可复用，未完成的区间可能需要重取。
- 点播支持未加密、由独立 TS 分片组成的 M3U8。暂不支持直播、加密分片和 fMP4。
- 要保留进度，请暂停任务。移除未完成任务会清理相关临时数据。移除已完成记录时默认保留本地文件。
- 更新 Windows 便携版前，请从托盘退出程序，保留程序旁的 `boltflow-data` 和下载文件旁的 `.boltflow.part` 目录。

<a id="build"></a>
## 从源码构建

两个平台共用 [Rust 下载引擎](src/lib.rs)。构建使用 Rust 2024 Edition，依赖版本固定在各自的 Cargo.lock 中。

<details>
<summary>Windows x64 · 桌面程序</summary>

需要 Rust MSVC 工具链、MSVC x64 和带有 `fxc.exe` 的 Windows SDK。在开发者 PowerShell 中执行以下命令。

```powershell
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=-crt-static'
cargo build --locked --release --target x86_64-pc-windows-msvc --manifest-path desktop/Cargo.toml --bin boltflow-desktop
dumpbin /dependents desktop\target\x86_64-pc-windows-msvc\release\boltflow-desktop.exe
```

如需制作便携包，请按 [Visual Studio 2022 再分发清单](https://learn.microsoft.com/en-us/visualstudio/releases/2022/redistribution#visual-c-runtime-files)核对各级依赖。将程序实际使用的原版 x64 Release 运行库从 Visual Studio 的 VC Redist 目录复制到 EXE 旁，保留许可和第三方声明。随包运行库需要由发布者维护更新。

</details>

<details>
<summary>Linux x86_64 · 命令行程序</summary>

构建需要 GCC、pkg-config、OpenSSL 开发文件和系统 CA 证书。预编译版本使用 glibc 2.34 或更高版本、OpenSSL 3 和 libgcc。

```bash
cargo build --release --locked --bin boltflow-cli
mkdir -p "$HOME/.local/bin"
install -m 755 target/release/boltflow-cli "$HOME/.local/bin/bf"
```

</details>

<a id="license"></a>
## 许可与致谢

Copyright © 2026 Zhenhui Xiong

BoltFlow 的原创部分可以由个人免费用于非商业目的，包括学习、修改、编译与免费分享。商业使用及其他超出许可范围的用途须另获授权。分享时请保留版权、[使用许可](LICENSE)与第三方声明，修改版须标明改动。

Windows 版所含 Microsoft 组件另有使用与再分发条件，详见 [LICENSE 第 5 节](LICENSE)。

桌面端使用 GPUI 和 GPUI Kit，界面图标来自 Lucide。第三方组件保留各自的授权。详见 [Apache 2.0](desktop/assets/LICENSE-APACHE)、[Lucide 与 Feather](desktop/assets/LICENSE-LUCIDE)、[Windows 平台补丁](desktop/vendor/gpui_platform_windows/README.md)和[第三方声明](licenses/)。
