//! 命令行入口。启动新的下载或使用既有任务目录继续，支持运行中调整参数。
use anyhow::Result;
use boltflow::{Controls, DownloadOptions, Network, Outcome, Progress, download_with};
#[cfg(not(target_os = "linux"))]
use clap::Parser;
use reqwest::Url;
use std::{
    io::{self, BufRead},
    path::Path,
    sync::{Arc, atomic::Ordering::Relaxed},
    time::{Duration, Instant},
};
use tokio::{sync::watch, time};

#[cfg(target_os = "linux")]
mod batch;
#[cfg(target_os = "linux")]
mod linux_cli;

#[cfg(not(target_os = "linux"))]
#[derive(Parser)]
#[command(
    version,
    about = "BoltFlow · HTTP(S) 下载器",
    after_help = "下载时输入 pause 或按 Ctrl+C 暂停。输入 limit 1024 修改限速，connections 4 调整并发。用原命令重新运行可继续支持分段的文件。"
)]
struct Args {
    /// 文件直链或未加密的点播 .m3u8 地址（输出为 TS）
    url: Url,
    /// 目标文件路径，不覆盖已有文件
    #[arg(short, long)]
    output: std::path::PathBuf,
    /// 每个任务的并发上限，可选 1、2、4、8、12、16、24、32
    #[arg(short = 'c', long, default_value_t = boltflow::DEFAULT_CONNECTIONS)]
    connections: usize,
    /// 全部并发请求合计的 KiB/s，0 表示不限速
    #[arg(long, default_value_t = 0)]
    limit_kib: u64,
    /// 在连接上限内按网速和服务器响应智能调节并发，默认固定
    #[arg(long)]
    ramp: bool,
    /// 用新链接核对原断点，匹配后继续下载
    #[arg(long)]
    renew: bool,
    /// 自定义请求 User-Agent
    #[arg(long, default_value = "")]
    user_agent: String,
    /// 代理 URL。留空跟随系统，direct 为直连
    #[arg(long, default_value = "")]
    proxy: String,
}

fn interactive(tx: watch::Sender<Controls>) {
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        let words: Vec<_> = line.split_whitespace().collect();
        let mut control = *tx.borrow();
        let result: Result<()> = match words.as_slice() {
            ["pause"] => {
                control.paused = true;
                Ok(())
            }
            ["limit", v] => v
                .parse()
                .map_err(anyhow::Error::from)
                .and_then(|kib| control.set_limit(kib)),
            ["connections", v] => v
                .parse()
                .map_err(anyhow::Error::from)
                .and_then(|n| control.set_connections(n)),
            _ => {
                eprintln!("请输入 pause、limit <KiB/s> 或 connections <数量>");
                continue;
            }
        };
        if let Err(e) = result {
            eprintln!("{e}");
            continue;
        }
        // 刚刚切换文件时可能暂时没有接收端，仍应记住用户的操作。
        tx.send_replace(control);
        if control.paused {
            break;
        }
        eprintln!("已应用 {}", words.join(" "));
    }
}

#[cfg(target_os = "linux")]
#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    linux_cli::run().await
}

#[cfg(not(target_os = "linux"))]
#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let args = Args::parse();
    let tx = start_controls(args.connections, args.limit_kib)?;
    transfer(
        args.url,
        &args.output,
        DownloadOptions {
            ramp: args.ramp,
            renew: args.renew,
            bandwidth: None,
            network: Network {
                user_agent: args.user_agent,
                proxy: args.proxy,
            },
        },
        &tx,
    )
    .await?;
    Ok(())
}

// 整批共用一个输入线程，切换任务时保留用户调整的限速和连接数。
fn start_controls(connections: usize, limit_kib: u64) -> Result<watch::Sender<Controls>> {
    let (tx, _) = watch::channel(Controls::new(connections, limit_kib)?);
    let console = tx.clone();
    std::thread::spawn(move || interactive(console));
    Ok(tx)
}

async fn transfer(
    url: Url,
    output: &Path,
    options: DownloadOptions,
    tx: &watch::Sender<Controls>,
) -> Result<Outcome> {
    let progress = Arc::new(Progress::default());
    let mut task = Box::pin(download_with(
        url,
        output,
        options,
        tx.subscribe(),
        progress.clone(),
    ));
    let mut interval = time::interval(Duration::from_millis(500));
    let mut last = None;
    let mut can_interrupt = true;
    let result = loop {
        tokio::select! {
            result = &mut task => break result?,
            signal = tokio::signal::ctrl_c(), if can_interrupt => {
                signal?;
                tx.send_modify(|c| c.paused = true);
                can_interrupt = false;
            }
            _ = interval.tick() => {
                let now = Instant::now();
                let received = progress.received.load(Relaxed);
                let saved = progress.saved.load(Relaxed);
                let total = progress.total.load(Relaxed);
                let active = progress.active.load(Relaxed);
                if progress.checking.load(Relaxed) {
                    let checked = progress.checked_bytes.load(Relaxed);
                    eprintln!("正在核对新链接与已保存分块 · {checked}/{saved} B");
                    continue;
                }
                if active == 0 { continue }
                let mode = if progress.may_restart.load(Relaxed) {
                    "单流，恢复时可能重传"
                } else if progress.resumable.load(Relaxed) { "可续传" } else { "单流，暂停需重下" };
                let speed = match last {
                    Some((prev, t)) => {
                        let kib = received.saturating_sub(prev) as f64 / 1024.0;
                        format!("{:.1} KiB/s", kib / now.duration_since(t).as_secs_f64())
                    }
                    None => "计算中".into(),
                };
                last = Some((received, now));
                let length = if total == 0 { "?".into() } else { total.to_string() };
                let parts = progress.media_segments.load(Relaxed);
                if parts>0 {
                    eprintln!("HLS | 已保存 {}/{parts} 片 | 已接收 {received} B | {speed}",progress.media_done.load(Relaxed));
                } else {
                    eprintln!("{mode} | {active} 路 | 已接收 {received}/{length} B | 已保存 {saved} B | {speed}");
                }
            }
        }
    };
    let checkpoints = progress.checkpoints.load(Relaxed);
    if let Some(s) = progress.connection_stats.get() {
        eprintln!(
            "智能调节 · 并发目标 {}–{} 路 · 调整 {} 次",
            s.min, s.max, s.changes
        );
    }
    if checkpoints > 0 {
        eprintln!(
            "断点提交 {checkpoints} 批 · 替换慢请求 {} 次 · 服务端退让 {} 次",
            progress.slow_replacements.load(Relaxed),
            progress.congestion_events.load(Relaxed)
        );
    }
    match &result {
        Outcome::Complete(size) => println!("完成 {size} B  {}", output.display()),
        Outcome::Paused {
            saved,
            resumable: true,
        } => println!("已暂停，可恢复 {saved} B"),
        Outcome::Paused {
            resumable: false, ..
        } => println!("已停止，尚无可恢复分块"),
    }
    Ok(result)
}
