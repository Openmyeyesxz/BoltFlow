//! Linux 命令行只负责输入、文件名和顺序调度。续传、校验和写盘共用下载引擎。
use super::{DownloadOptions, Network, Outcome, Url, batch, start_controls, transfer};
use anyhow::{Context, Result, ensure};
use clap::Parser;
use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(
    name = "bf",
    bin_name = "bf",
    version,
    about = "BoltFlow · 下载文件或链接清单",
    after_help = "示例：bf 'https://example.org/file.zip'\n      bf -c -n 8 'https://example.org/file.zip'\n      bf -i links.tsv -d downloads\n\n下载时按 Ctrl+C 或输入 pause 暂停。再次运行原命令会自动续传有效断点。"
)]
struct Args {
    /// HTTP(S) 链接，也可以直接给出 TXT、CSV 或 TSV 文件
    #[arg(
        value_name = "URL|FILE",
        required_unless_present = "input",
        conflicts_with = "input"
    )]
    source: Option<String>,
    /// 从 UTF-8 文件中读取链接
    #[arg(short='i',long,value_name="FILE",conflicts_with_all=["output","renew"])]
    input: Option<PathBuf>,
    /// 继续下载，目标文件已存在时按名称跳过
    #[arg(short = 'c', long = "continue")]
    resume: bool,
    /// 单个文件的保存路径
    #[arg(short = 'o', long, value_name = "FILE", conflicts_with = "dir")]
    output: Option<PathBuf>,
    /// 保存目录，默认当前目录
    #[arg(short = 'd', long, value_name = "DIR")]
    dir: Option<PathBuf>,
    /// 连接数，可选 1、2、4、8、12、16、24、32
    #[arg(short = 'n', long, default_value_t = boltflow::DEFAULT_CONNECTIONS)]
    connections: usize,
    /// 限速 KiB/s，0 表示不限速
    #[arg(short = 'l', long, default_value_t = 0)]
    limit_kib: u64,
    /// 智能调节并发，最多从 4 路起步，不超过 -n 指定的上限
    #[arg(short = 'r', long)]
    ramp: bool,
    /// 更新链接，使用 -o 指向原任务的输出路径
    #[arg(long, requires = "output")]
    renew: bool,
    /// 自定义请求标识
    #[arg(long, default_value = "", hide_default_value = true)]
    user_agent: String,
    /// 代理地址，direct 为直连，默认跟随系统
    #[arg(long, default_value = "", hide_default_value = true)]
    proxy: String,
}

// 保留旧版的 -c 8 和 -c8。单独的 -c 与 wget 的继续下载用法一致。
fn arguments() -> Vec<OsString> {
    let mut args: Vec<_> = std::env::args_os().collect();
    for i in 1..args.len() {
        if args[i] == "--" {
            break;
        }
        let Some(arg) = args[i].to_str() else {
            continue;
        };
        if arg == "-c"
            && args
                .get(i + 1)
                .and_then(|v| v.to_str())
                .is_some_and(|n| n.parse::<usize>().is_ok())
        {
            args[i] = "-n".into();
        } else if let Some(n) = arg.strip_prefix("-c") {
            let n = n.trim_start_matches('=');
            if n.parse::<usize>().is_ok() {
                args[i] = format!("-n{n}").into();
            }
        }
    }
    args
}

fn filename(url: &Url) -> String {
    let raw = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or("");
    let decoded = percent_encoding::percent_decode_str(raw).decode_utf8_lossy();
    let mut name = decoded.replace(|c: char| c == '/' || c == '\\' || c.is_control(), "_");
    if matches!(name.trim(), "" | "." | "..") {
        name = "download".into();
    }
    if boltflow::is_hls(url) {
        let mut path = PathBuf::from(name);
        path.set_extension("ts");
        return path.to_string_lossy().into_owned();
    }
    name
}

// 编号只取决于清单顺序，不随本地文件是否已完成而变化，重跑可以命中原断点。
fn assign_name(names: &mut HashMap<String, usize>, base: String) -> String {
    let mut number = names.get(&base).copied().unwrap_or(0);
    if number == 0 {
        names.insert(base.clone(), 1);
        return base;
    }
    let path = Path::new(&base);
    let stem = path.file_stem().unwrap().to_string_lossy();
    let ext = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    loop {
        let candidate = format!("{stem} ({number}){ext}");
        number += 1;
        if !names.contains_key(&candidate) {
            names.insert(base, number);
            names.insert(candidate.clone(), 1);
            return candidate;
        }
    }
}

pub(super) async fn run() -> Result<()> {
    let args = Args::parse_from(arguments());
    let source = args.source.as_deref().unwrap_or_default();
    let list = args.input.as_deref().or_else(|| {
        if source.contains("://") {
            None
        } else {
            Some(Path::new(source))
        }
    });
    let links = if let Some(file) = list {
        ensure!(
            args.output.is_none() && !args.renew,
            "批量下载用 -d 指定目录"
        );
        batch::read_urls(file)?
    } else {
        vec![source.to_owned()]
    };
    let network = Network {
        user_agent: args.user_agent,
        proxy: args.proxy,
    };
    network.validate()?;
    let tx = start_controls(args.connections, args.limit_kib)?;
    let folder = args.dir.unwrap_or_default();
    let total = links.len();
    let mut names = HashMap::new();
    let (mut success, mut skipped, mut failed) = (0, 0, 0);
    for (i, link) in links.into_iter().enumerate() {
        if tx.borrow().paused {
            break;
        }
        let url = Url::parse(&link).context("无效的下载链接")?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "只支持 HTTP 和 HTTPS"
        );
        let path = args
            .output
            .clone()
            .unwrap_or_else(|| folder.join(assign_name(&mut names, filename(&url))));
        if (list.is_some() || args.resume) && path.is_file() {
            eprintln!("已存在，按文件名跳过 {}", path.display());
            skipped += 1;
            continue;
        }
        if list.is_some() {
            eprintln!("[{}/{total}] {}", i + 1, path.display());
        }
        let options = DownloadOptions {
            network: network.clone(),
            ramp: args.ramp,
            renew: args.renew,
            bandwidth: None,
        };
        match transfer(url, &path, options, &tx).await {
            Ok(Outcome::Complete(_)) => success += 1,
            Ok(Outcome::Paused { .. }) => break,
            Err(e) if list.is_some() => {
                failed += 1;
                eprintln!("{} 下载失败 · {e:#}", path.display());
            }
            Err(e) => return Err(e),
        }
    }
    if list.is_some() {
        let remaining = total - success - skipped - failed;
        eprintln!("完成 {success} · 跳过 {skipped} · 失败 {failed} · 剩余 {remaining}");
    }
    ensure!(failed == 0, "清单中有 {failed} 项失败");
    Ok(())
}
