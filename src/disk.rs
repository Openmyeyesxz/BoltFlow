//! 分段写盘。网络侧以有界通道发送正文及完整区间，慢盘会使生产者自然等待。
use crate::{
    Block, Progress,
    storage::{Pieces, Target, Version},
};
use anyhow::Result;
use std::{
    sync::{Arc, atomic::Ordering::Relaxed},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{self, Instant},
};

pub(crate) enum Write {
    Data(u64, Vec<u8>),
    Complete(u64, usize),
}

const BATCH_BYTES: u64 = 16 * 1024 * 1024;
const BATCH_TIME: Duration = Duration::from_millis(100);

/// 写盘线程独立持有目标锁。即使上层丢弃下载 future，也不会与下一次续传同时写入。
pub(crate) fn start(
    target: Arc<Target>,
    mut pieces: Pieces,
    version: Arc<Version>,
    progress: Arc<Progress>,
    mut input: mpsc::Receiver<Write>,
) -> JoinHandle<Result<Pieces>> {
    tokio::task::spawn_blocking(move || {
        let _guard = target;
        // 同步 I/O 只在阻塞线程池运行。未收到完整响应时休眠，无周期刷盘。
        tokio::runtime::Handle::current().block_on(async {
            let mut ranges = Vec::new();
            let mut bytes = 0;
            let mut deadline = Instant::now();
            loop {
                let message = if ranges.is_empty() {
                    input.recv().await
                } else if bytes >= BATCH_BYTES || Instant::now() >= deadline {
                    None
                } else {
                    time::timeout_at(deadline, input.recv())
                        .await
                        .unwrap_or(None)
                };
                match message {
                    Some(Write::Data(offset, data)) => pieces.write_pending(offset, &data)?,
                    Some(Write::Complete(index, count)) => {
                        if ranges.is_empty() {
                            deadline = Instant::now() + BATCH_TIME;
                        }
                        ranges.push((index, count));
                        bytes += count as u64 * version.block_bytes;
                    }
                    None => {
                        if ranges.is_empty() {
                            return Ok(pieces);
                        }
                        // 暂停、失败或正常结束都会关闭发送端，先提交所有已收到的完整区间。
                        pieces.checkpoint(&mut ranges, &version)?;
                        progress.checkpoints.fetch_add(1, Relaxed);
                        for (index, count) in ranges.drain(..) {
                            progress.blocks.mark(index as usize, count, Block::Saved);
                        }
                        progress.saved.store(pieces.saved, Relaxed);
                        progress
                            .accepted
                            .store(true, std::sync::atomic::Ordering::Release);
                        bytes = 0;
                    }
                }
            }
        })
    })
}
