<div align="center">
  <p><strong>English</strong> · <a href="README.zh-CN.md">简体中文</a></p>
  <img src="desktop/assets/boltflow.svg" width="108" height="108" alt="BoltFlow lightning icon" />
  <h1>BoltFlow</h1>
  <p><strong>A lightweight download manager that stays out of your way</strong></p>
  <p>Native Windows app · Linux command line · Rust</p>
  <p>
    <a href="#speed">Download time</a> ·
    <a href="#windows">Windows</a> ·
    <a href="#linux">Linux</a> ·
    <a href="#resume">Resuming downloads</a> ·
    <a href="#build">Build</a> ·
    <a href="#license">License</a>
  </p>
</div>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/home-dark.png" />
    <img src="docs/images/home-light.png" alt="BoltFlow showing two downloads in progress and one completed file" width="820" />
  </picture>
</p>

Paste a link and press <kbd>Enter</kbd>. The Windows home screen shows up to three downloads. Open the full list to reorder queued files, inspect individual blocks, or replace an expired link. Downloads can continue in the system tray.

| Feature | Windows app | Linux `bf` |
| --- | --- | --- |
| HTTP and HTTPS | Multiple connections, dynamic ranges | Multiple connections, dynamic ranges |
| Resume | Pause, resume, and reconnect automatically | Reuse saved progress automatically, or use `-c` |
| Batch downloads | Paste multiple links or import TXT and CSV files | Read TXT, CSV, and TSV files and keep the first occurrence of each link |
| Speed limits | Global and per-file limits | Set a limit with `-l` or change it during a download |
| On-demand M3U8 | Save as a TS file | Save as a TS file |

<a id="speed"></a>
## Download time for one 3.08 GiB file

![BoltFlow with 4 connections by default took 9m 40.4s. Microsoft Edge took 18m 17.5s.](docs/images/download-speed.png)

<a id="windows"></a>
## Windows app

Extract the entire x64 portable ZIP to a writable folder. Keep the runtime DLL next to `BoltFlow.exe` and open the app. Read the license in English or Simplified Chinese and select **Agree and continue**. BoltFlow saves only the accepted license version locally. You can read it again in **Settings → About**.

The app uses system fonts. To switch to English, open the gear menu, select **Desktop**, then choose **English**. The same tab lets you choose light, dark, or system appearance.

- **Start a download** BoltFlow can fill in a single link from your clipboard. Select the icon on the left of the input to check the file name, size, and resume support.
- **Connections** The default is 4 fixed connections. Select **Adaptive** in **Settings → General** or under **Transfer** for a new download. With a limit of 8, BoltFlow starts with 4 and adjusts to throughput and server response times. It backs off when extra connections do little to improve speed.
- **Queue** Select the ellipsis below the downloads to open the full list. Drag waiting items to reorder them. Expand a download to see its blocks and change the connection or speed limit.
- **Background downloads** Closing the window keeps BoltFlow in the system tray by default. The optional floating monitor shows the current speed. Drag its icon to move it, click to restore the main window, or right-click to hide the monitor.

<details>
<summary>Keyboard shortcuts</summary>

| Shortcut | Action |
| --- | --- |
| <kbd>Ctrl</kbd> + <kbd>N</kbd> | New download |
| <kbd>Ctrl</kbd> + <kbd>B</kbd> | Batch download |
| <kbd>Ctrl</kbd> + <kbd>F</kbd> | Search downloads |
| <kbd>Ctrl</kbd> + <kbd>A</kbd> | Select all matching downloads in the list |
| <kbd>Space</kbd> | Pause or resume selected downloads |
| <kbd>Delete</kbd> | Open the removal confirmation |
| <kbd>Esc</kbd> | Clear the selection or go back |

</details>

<a id="linux"></a>
## Linux command line

Extract the archive on Linux x86_64 and run `./bf`. To call `bf` from any directory, install it in your user bin directory.

```bash
tar -xzf bf-v1.0-linux-x86_64.tar.gz
mkdir -p "$HOME/.local/bin"
install -m 755 bf "$HOME/.local/bin/bf"
export PATH="$HOME/.local/bin:$PATH"
bf --help
```

Replace the example URL with your own. Keep the single quotes around links with query parameters.

```bash
# Save in the current directory using the file name from the URL
bf 'https://example.org/file.zip'

# Resume with up to 8 connections and a 4 MiB/s limit
bf -c -n 8 -l 4096 'https://example.org/file.zip'

# Adjust automatically up to 8 connections
bf -r -n 8 'https://example.org/file.zip'

# Download from a list
bf -i links.txt -d downloads
bf links.csv
bf links.tsv
```

Press <kbd>Ctrl</kbd> + <kbd>C</kbd> or type `pause` to pause. Run the same command again to resume. During a transfer, type `limit 0` to remove the speed limit or `connections 4` to set the connection limit to 4.

Save lists as UTF-8. Use one link per line in TXT files. CSV and TSV files may have headers. BoltFlow reads links from left to right, removes duplicates, and downloads them in order. Files with the same name are numbered in that order. Batch mode and `-c` skip existing files by name without checking their contents. Keep the list order and destination directory unchanged when rerunning a batch.

<a id="resume"></a>
## Resuming downloads and keeping files

- Resuming a direct link depends on the server's range support and file version information. BoltFlow reuses confirmed blocks. It may have to fetch unfinished ranges again.
- M3U8 support covers unencrypted, on-demand playlists with self-contained TS segments. Live streams, encrypted segments, and fMP4 are unsupported.
- Pause to keep progress. Removing an unfinished download also removes its temporary data. Removing a completed entry keeps the local file by default.
- Before updating the Windows app, exit from the tray. Keep the `boltflow-data` folder beside the app and the `.boltflow.part` directories beside unfinished downloads.

<a id="build"></a>
## Build from source

Both platforms share the [Rust download engine](src/lib.rs). The project uses Rust 2024 Edition. Each Cargo.lock pins the dependencies for its target.

<details>
<summary>Windows x64 desktop app</summary>

Install the Rust MSVC toolchain, MSVC x64 tools, and the Windows SDK with `fxc.exe`. Run these commands in Developer PowerShell.

```powershell
$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = '-C target-feature=-crt-static'
cargo build --locked --release --target x86_64-pc-windows-msvc --manifest-path desktop/Cargo.toml --bin boltflow-desktop
dumpbin /dependents desktop\target\x86_64-pc-windows-msvc\release\boltflow-desktop.exe
```

For a portable package, check all runtime dependencies against the [Visual Studio 2022 redistribution list](https://learn.microsoft.com/en-us/visualstudio/releases/2022/redistribution#visual-c-runtime-files). Copy the required unmodified x64 Release DLLs from the Visual Studio VC Redist directory next to the executable. Include the license and third-party notices, and keep the bundled runtimes up to date.

</details>

<details>
<summary>Linux x86_64 command line</summary>

Building requires GCC, pkg-config, OpenSSL development files, and system CA certificates. The prebuilt binary requires glibc 2.34 or later, OpenSSL 3, and libgcc.

```bash
cargo build --release --locked --bin boltflow-cli
mkdir -p "$HOME/.local/bin"
install -m 755 target/release/boltflow-cli "$HOME/.local/bin/bf"
```

</details>

<a id="license"></a>
## License and credits

Copyright © 2026 Zhenhui Xiong

Individuals may use, study, modify, build, and share the original parts of BoltFlow free of charge for personal, non-commercial purposes. Commercial use and other uses outside the [license](LICENSE) require separate permission. Keep the copyright, license, and third-party notices when sharing, and identify any modifications.

Microsoft components in the Windows package have additional terms for use and redistribution. See [section 5 of the license](LICENSE).

The desktop app uses GPUI, GPUI Kit, and Lucide icons. Third-party components retain their own licenses. See [Apache 2.0](desktop/assets/LICENSE-APACHE), [Lucide and Feather](desktop/assets/LICENSE-LUCIDE), the [Windows platform patch](desktop/vendor/gpui_platform_windows/README.md), and [third-party notices](licenses/).
