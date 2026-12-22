//! 独立的下载任务 API。UI 可以在后台异步运行任务，以 watch 通道调参和暂停。
mod adaptive;
mod blocks;
mod disk;
mod hls;
mod http;
mod issue;
pub mod locale;
mod metadata;
mod scheduler;
mod single;
mod space;
mod storage;
mod transfer;
pub use adaptive::ConnectionStats;
pub use blocks::{Block, BlockMap, Snapshot};
pub use issue::Issue;
pub use metadata::{FileInfo, inspect};
pub use storage::{CheckpointInfo, inspect_checkpoint, partial_path, recover_checkpoint};
pub use storage::{clean_interrupted, remove_task_files};
pub use transfer::Bandwidth;

use crate::locale::tr;
use anyhow::{Context, Result, ensure};
use reqwest::{Client, Proxy, Url, header::HeaderValue};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::sync::watch;
use transfer::Rate;

/// 新任务按初始限速选择恢复粒度，续传沿用清单。单次请求最多合并 8 MiB。
const BLOCK_BYTES: u64 = 2 * 1024 * 1024;
const MIN_BLOCK_BYTES: u64 = 128 * 1024;
const RANGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_GROUP: usize = (RANGE_BYTES / MIN_BLOCK_BYTES) as usize;
pub const CONNECTIONS: [usize; 8] = [1, 2, 4, 8, 12, 16, 24, 32];
pub const DEFAULT_CONNECTIONS: usize = 4;

/// 空代理地址沿用系统配置，direct 表示显式直连。网络设置只在新请求会话创建时读取。
#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct Network {
    pub user_agent: String,
    pub proxy: String,
}

impl Network {
    pub fn validate(&self) -> Result<()> {
        HeaderValue::from_str(&self.user_agent)
            .context(tr("User-Agent 含无效字符", "Invalid User-Agent"))?;
        if !matches!(self.proxy.as_str(), "" | "direct") {
            let p = Url::parse(&self.proxy).context(tr(
                "代理地址需要包含协议、主机和端口",
                "Proxy URL requires a scheme, host and port",
            ))?;
            ensure!(
                matches!(
                    p.scheme(),
                    "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
                ) && p.host().is_some()
                    && p.port_or_known_default().is_some()
                    && matches!(p.path(), "" | "/")
                    && p.query().is_none()
                    && p.fragment().is_none(),
                tr(
                    "请输入 HTTP、HTTPS、SOCKS4 或 SOCKS5 代理地址",
                    "Enter an HTTP, HTTPS, SOCKS4 or SOCKS5 proxy URL"
                )
            );
            ensure!(
                p.username().is_empty() && p.password().is_none(),
                tr(
                    "代理设置不保存账号密码",
                    "Proxy credentials are unsupported"
                )
            );
            Proxy::all(p).context(tr("代理地址无效", "Invalid proxy URL"))?;
        }
        Ok(())
    }
    fn client(&self) -> Result<Client> {
        self.validate()?;
        let ua = if self.user_agent.is_empty() {
            concat!("BoltFlow/", env!("CARGO_PKG_VERSION"))
        } else {
            &self.user_agent
        };
        let mut builder = Client::builder()
            .user_agent(ua)
            .connect_timeout(Duration::from_secs(12))
            .read_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::limited(8));
        match self.proxy.as_str() {
            "" => {}
            "direct" => builder = builder.no_proxy(),
            addr => builder = builder.proxy(Proxy::all(addr)?),
        }
        Ok(builder.build()?)
    }
}

#[derive(Default)]
pub struct DownloadOptions {
    pub network: Network,
    /// 智能调节仅作用于支持分段的文件，始终遵守 Controls 的连接上限。
    pub ramp: bool,
    /// 仅用户明确更新链接时，允许重新核验并绑定已有断点。
    pub renew: bool,
    pub bandwidth: Option<Arc<Bandwidth>>,
}

pub fn is_hls(url: &Url) -> bool {
    url.path().to_ascii_lowercase().ends_with(".m3u8")
}

/// 只对传输中断安排重连。HTTP 状态码、版本冲突和磁盘错误都需要单独处理。
pub fn is_network_interruption(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    let Some(e) = error.downcast_ref::<reqwest::Error>() else {
        return false;
    };
    e.is_timeout()
        || e.is_body()
        || e.is_decode()
        || error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
            .any(|io| {
                matches!(
                    io.kind(),
                    ErrorKind::ConnectionAborted
                        | ErrorKind::ConnectionReset
                        | ErrorKind::NotConnected
                        | ErrorKind::ConnectionRefused
                        | ErrorKind::NetworkDown
                        | ErrorKind::HostUnreachable
                        | ErrorKind::NetworkUnreachable
                        | ErrorKind::TimedOut
                        | ErrorKind::UnexpectedEof
                        | ErrorKind::BrokenPipe
                ) || matches!(io.raw_os_error(), Some(11001 | 11002 | 11004))
            })
}

#[derive(Clone, Copy)]
pub struct Controls {
    connections: usize,
    bytes_per_second: u64,
    pub paused: bool,
}
impl Controls {
    pub fn new(connections: usize, kib_per_second: u64) -> Result<Self> {
        ensure!(
            CONNECTIONS.contains(&connections),
            local_format!(
                "连接上限可选 {CONNECTIONS:?}",
                "Supported connection counts · {CONNECTIONS:?}"
            )
        );
        Ok(Self {
            connections,
            bytes_per_second: kib_per_second
                .checked_mul(1024)
                .ok_or_else(|| anyhow::anyhow!(tr("限速数值过大", "Speed limit is too high")))?,
            paused: false,
        })
    }
    pub fn set_limit(&mut self, kib: u64) -> Result<()> {
        self.bytes_per_second = Self::new(self.connections, kib)?.bytes_per_second;
        Ok(())
    }
    pub fn set_connections(&mut self, count: usize) -> Result<()> {
        self.connections = Self::new(count, 0)?.connections;
        Ok(())
    }
}

/// 每次运行使用新的进度对象。received 含在途字节，saved 只计入可恢复或已发布的字节。
#[derive(Default)]
pub struct Progress {
    pub total: AtomicU64,
    pub received: AtomicU64,
    pub saved: AtomicU64,
    pub active: AtomicUsize,
    pub resumable: AtomicBool,
    /// 已有本地前缀，但服务端尚未证明接受断点偏移。
    pub may_restart: AtomicBool,
    pub retries: AtomicUsize,
    pub slow_replacements: AtomicUsize,
    pub congestion_events: AtomicUsize,
    pub connection_stats: std::sync::OnceLock<ConnectionStats>,
    pub checkpoints: AtomicUsize,
    pub checking: AtomicBool,
    pub checked_bytes: AtomicU64,
    pub accepted: AtomicBool,
    pub media_segments: AtomicUsize,
    pub media_done: AtomicUsize,
    pub blocks: BlockMap,
}
#[derive(Debug)]
pub enum Outcome {
    Complete(u64),
    Paused { saved: u64, resumable: bool },
}

pub async fn download(
    url: Url,
    output: &Path,
    ramp: bool,
    controls: watch::Receiver<Controls>,
    progress: Arc<Progress>,
) -> Result<Outcome> {
    download_with(
        url,
        output,
        DownloadOptions {
            ramp,
            ..Default::default()
        },
        controls,
        progress,
    )
    .await
}

fn normalize_url(mut url: Url) -> Result<Url> {
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        tr(
            "目前只支持 HTTP 和 HTTPS",
            "Only HTTP and HTTPS are supported"
        )
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        tr(
            "不支持网址中嵌入账号密码",
            "URLs containing credentials are unsupported"
        )
    );
    url.set_fragment(None);
    Ok(url)
}

// 仅取消网络侧操作。分段任务还需等待有界写入队列排空，再报告可续传的字节数。
async fn while_running<T>(
    controls: &watch::Receiver<Controls>,
    work: impl Future<Output = Result<T>>,
) -> Result<Option<T>> {
    let mut rx = controls.clone();
    tokio::select! {
        biased;
        Ok(_) = rx.wait_for(|s| s.paused) => Ok(None),
        value = work => value.map(Some),
    }
}

pub async fn download_with(
    url: Url,
    output: &Path,
    options: DownloadOptions,
    controls: watch::Receiver<Controls>,
    progress: Arc<Progress>,
) -> Result<Outcome> {
    let url = normalize_url(url)?;
    let target = Arc::new(storage::Target::acquire(output)?);
    let kind = storage::checkpoint_kind(&target.work)?;
    let media = is_hls(&url);
    if let Some(kind) = kind {
        ensure!(
            matches!(kind, storage::Kind::Media) == media,
            Issue::Version
        );
    }
    let previous = target.recover()?;
    if let Some(known) = &previous {
        let old = &known.version;
        ensure!(options.renew || old.source == url.as_str(), Issue::Version);
        // 同一任务已完整落盘、仅最后的文件名冲突等阻止发布时，不再需要网络或代理。
        // 显式换链仍走来源核验，不能只凭相同长度或同名文件复用内容。
        if !options.renew && known.saved == old.length && !is_hls(&url) {
            let size = old.length;
            let blocks = size.div_ceil(old.block_bytes) as usize;
            progress.total.store(size, Relaxed);
            progress.saved.store(size, Relaxed);
            progress.received.store(size, Relaxed);
            progress.blocks.start(blocks, Some(&[]));
            progress.resumable.store(true, Relaxed);
            if controls.borrow().paused {
                return Ok(Outcome::Paused {
                    saved: size,
                    resumable: true,
                });
            }
            let version = old.clone();
            storage::Pieces::open(&target, &version, previous)?.publish(&target, size)?;
            progress.accepted.store(true, Relaxed);
            return Ok(Outcome::Complete(size));
        }
    }
    let client = options.network.client()?;
    let rate = Arc::new(Rate::new(
        controls.clone(),
        progress.clone(),
        options.bandwidth,
    ));
    let transfer = async {
        if media {
            return while_running(
                &controls,
                hls::download(&target, client, url, rate, options.renew),
            )
            .await;
        }
        if matches!(kind, Some(storage::Kind::Stream)) {
            return single::download(&target, client, url, rate, options.renew, None).await;
        }
        let probe = http::probe(&client, &url, output, &progress);
        let Some(source) = while_running(&controls, probe).await? else {
            return Ok(None);
        };
        match source {
            http::Source::Ranged(v, allow_html) => {
                transfer::segmented(
                    target,
                    previous,
                    client,
                    v,
                    rate,
                    options.ramp,
                    options.renew,
                    allow_html,
                )
                .await
            }
            http::Source::Stream(response, allow_html) => {
                if previous.is_none()
                    && response.content_length().is_some_and(|size| size > 0)
                    && http::strong_etag(&response).is_some()
                {
                    return single::download(
                        &target,
                        client,
                        url,
                        rate,
                        options.renew,
                        Some(response),
                    )
                    .await;
                }
                while_running(
                    &controls,
                    transfer::single(&target, response, rate, allow_html),
                )
                .await
            }
        }
    };
    let result = transfer.await.map(|finished| match finished {
        None => Outcome::Paused {
            saved: progress.saved.load(Relaxed),
            resumable: progress.resumable.load(Relaxed),
        },
        Some(size) => Outcome::Complete(size),
    });
    progress.active.store(0, Relaxed);
    progress.checking.store(false, Relaxed);
    result
}
