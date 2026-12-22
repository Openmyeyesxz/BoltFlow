//! 每个任务独立调度。完整校验响应后才把提交标记送入与正文共用的写盘队列。
use crate::locale::tr;
use crate::{
    Controls, Progress,
    adaptive::Adaptive,
    disk, http,
    scheduler::{Job, Origin, Origins, Scheduler},
    storage::{Pieces, Target, Version},
};
use anyhow::{Context, Result, ensure};
use reqwest::{Client, Response};
use std::{
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc, watch},
    task::JoinSet,
    time::{self, Instant},
};

// 以首次收到数据为起点。允许后续请求用回最多 100 ms 的网络等待时间，
// 避免将等待响应头的时间重复计入限速。更改上限后不继承旧额度。
#[derive(Default)]
struct Pace {
    next: Option<(u64, Instant)>,
}

impl Pace {
    fn reserve(&mut self, now: Instant, bytes: u64, cap: u64) -> Instant {
        let from = match self.next {
            Some((old, at)) if old == cap => at.max(now - Duration::from_millis(100)),
            _ => now,
        };
        let next = from + Duration::from_secs_f64(bytes as f64 / cap as f64);
        self.next = Some((cap, next));
        next
    }
}

/// 所有任务共用一个全局时间预算；单任务限速仍独立生效。
#[derive(Default)]
pub struct Bandwidth {
    limit: AtomicU64,
    clock: Mutex<Pace>,
    origins: Origins,
}

impl Bandwidth {
    pub fn set_kib(&self, kib: u64) -> Result<()> {
        let limit = kib
            .checked_mul(1024)
            .context(tr("全局限速数值过大", "The total speed limit is too high"))?;
        self.limit.store(limit, Relaxed);
        Ok(())
    }
    async fn wait(&self, mut bytes: u64) {
        while bytes > 0 {
            if self.limit.load(Relaxed) == 0 {
                return;
            }
            let mut clock = self.clock.lock().await;
            let cap = self.limit.load(Relaxed);
            if cap == 0 {
                return;
            }
            let n = bytes.min((cap / 50).max(1));
            let now = Instant::now();
            let next = clock.reserve(now, n, cap);
            if next > now {
                time::sleep_until(next).await;
            }
            bytes -= n;
        }
    }
}

pub(crate) struct Rate {
    pub(crate) controls: watch::Receiver<Controls>,
    deadline: Mutex<Pace>,
    pub progress: Arc<Progress>,
    global: Option<Arc<Bandwidth>>,
}

impl Rate {
    pub fn new(
        controls: watch::Receiver<Controls>,
        progress: Arc<Progress>,
        global: Option<Arc<Bandwidth>>,
    ) -> Self {
        Self {
            controls,
            deadline: Mutex::default(),
            progress,
            global,
        }
    }

    fn limited(&self) -> bool {
        self.ceiling().is_some()
    }

    // 0 表示无限制，调度和限速使用同一组实时配置。
    fn ceiling(&self) -> Option<u64> {
        let local = self.controls.borrow().bytes_per_second;
        let global = self.global.as_ref().map_or(0, |g| g.limit.load(Relaxed));
        [local, global].into_iter().filter(|&n| n > 0).min()
    }

    fn lanes(requested: usize, ceiling: Option<u64>) -> usize {
        // 低速时优先写完在途块，避免带宽在多条连接上摊薄后长时间无法续传。
        let Some(cap) = ceiling else {
            return requested;
        };
        requested.min((cap / (1024 * 1024)).max(1) as usize)
    }

    fn initial_block_bytes(&self) -> u64 {
        // 按每路约半秒的预算划分独立、可验证的小区间。不限速时维持原有大块吞吐。
        let mut block = crate::BLOCK_BYTES;
        let Some(cap) = self.ceiling() else {
            return block;
        };
        let requested = self.controls.borrow().connections;
        let lanes = Self::lanes(requested, Some(cap)) as u64;
        let budget = cap / (2 * lanes);
        while block > budget && block > crate::MIN_BLOCK_BYTES {
            block /= 2;
        }
        block
    }

    // 所有请求共用一个节拍。每次最多占用约 25 ms，下一轮重新读取动态上限。
    pub async fn consume(&self, len: usize) {
        if !self.limited() {
            if !self.progress.checking.load(Relaxed) {
                self.progress.received.fetch_add(len as u64, Relaxed);
            }
            return;
        }
        let mut left = len as u64;
        while left > 0 {
            let mut deadline = self.deadline.lock().await;
            let limit = self.controls.borrow().bytes_per_second;
            let mut n = left;
            if limit > 0 {
                n = n.min((limit / 40).max(1));
            }
            // 限速很低时也按小步更新进度，避免等整段响应读完才刷新速度。
            if let Some(global) = &self.global {
                let cap = global.limit.load(Relaxed);
                if cap > 0 {
                    n = n.min((cap / 50).max(1));
                }
            }
            if limit > 0 {
                let now = Instant::now();
                // 全局队列中已等待的时间也计入本任务的限速间隔。
                let next = deadline.reserve(now, n, limit);
                if next > now {
                    time::sleep_until(next).await;
                }
            }
            if let Some(global) = &self.global {
                global.wait(n).await;
            }
            if !self.progress.checking.load(Relaxed) {
                self.progress.received.fetch_add(n, Relaxed);
            }
            left -= n;
        }
    }
}

// 网络任务不持有文件句柄。每路只攒 256 KiB，慢磁盘通过有界队列反压网络。
// 重试从区间首字节覆盖临时数据。只有完整且校验通过的响应才能更新位图。
const STAGING: usize = 256 * 1024;

#[derive(Debug)]
struct Slow;
impl std::fmt::Display for Slow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr("分段传输过慢", "Slow range request"))
    }
}
impl std::error::Error for Slow {}

async fn stream_range(
    client: &Client,
    version: &Version,
    job: Job,
    rate: &Rate,
    writes: &mpsc::Sender<disk::Write>,
    peer: &watch::Receiver<Option<(Instant, u64)>>,
    allow_html: bool,
) -> Result<(usize, Duration, Duration)> {
    let start = version.range(job.index).0;
    let len = (version.range(job.index + job.count as u64 - 1).1 - start) as usize;
    let received = AtomicU64::new(0);
    let protected = AtomicBool::new(rate.limited());
    let began = Instant::now();
    let transfer = async {
        let mut response = http::range_response(client, version, job.index, job.count).await?;
        let headers = began.elapsed();
        let check_first = !crate::metadata::check_type(&response, allow_html)? && start == 0;
        let mut buffer = Vec::with_capacity(STAGING.min(len));
        let mut pos = start;
        let mut total = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            ensure!(
                chunk.len() <= len - total,
                tr("响应超出请求区间", "Response exceeds the requested range")
            );
            if rate.limited() {
                protected.store(true, Relaxed);
            }
            rate.consume(chunk.len()).await;
            total += chunk.len();
            received.store(total as u64, Relaxed);
            // 字节收齐后只等待响应结束和写盘。仍校验 EOF 及超长正文，不再替换此请求。
            if total == len {
                protected.store(true, Relaxed);
            }
            let mut slice = &chunk[..];
            while !slice.is_empty() {
                let n = slice.len().min(STAGING - buffer.len());
                buffer.extend_from_slice(&slice[..n]);
                slice = &slice[n..];
                if buffer.len() == STAGING {
                    if check_first && pos == 0 {
                        crate::metadata::check_prefix(&buffer)?;
                    }
                    if writes.capacity() == 0 {
                        protected.store(true, Relaxed);
                    }
                    writes
                        .send(disk::Write::Data(pos, buffer))
                        .await
                        .context(tr("磁盘写入已停止", "Disk writer stopped"))?;
                    pos += STAGING as u64;
                    buffer = Vec::with_capacity(STAGING.min(len - total + slice.len()));
                }
            }
        }
        ensure!(total == len, tr("分块未收完整", "Incomplete block"));
        if !buffer.is_empty() {
            if check_first && pos == 0 {
                crate::metadata::check_prefix(&buffer)?;
            }
            writes
                .send(disk::Write::Data(pos, buffer))
                .await
                .context(tr("磁盘写入已停止", "Disk writer stopped"))?;
        }
        // 正文和完整标记由同一通道按序发送。暂停时即使调度器尚未取回结果，
        // 已校验且入队的区间也会随写入队列一起提交。
        writes
            .send(disk::Write::Complete(job.index, job.count))
            .await
            .context(tr("磁盘写入已停止", "Disk writer stopped"))?;
        Ok((total, began.elapsed(), headers))
    };
    tokio::pin!(transfer);
    let mut last = 0;
    let mut last_progress = began;
    // 单个区间只允许主动换路一次。主动限速、磁盘积压、接近完成时不干预。
    let result = loop {
        tokio::select! {
            result = &mut transfer => break result,
            _ = time::sleep(Duration::from_secs(2)), if job.attempt == 0 && !protected.load(Relaxed) => {}
        }
        if rate.limited() || protected.load(Relaxed) {
            protected.store(true, Relaxed);
            continue;
        }
        let n = received.load(Relaxed);
        if n != last {
            last_progress = Instant::now();
            last = n;
        }
        // 只参考本次请求发出后完成的并行请求。首字节之前由 HTTP 超时控制。
        let Some((at, peer_speed)) = *peer.borrow() else {
            continue;
        };
        if n == 0 || at < began || at.elapsed() > Duration::from_secs(8) {
            continue;
        }
        let speed = n as f64 / began.elapsed().as_secs_f64();
        let remaining = (len as u64 - n) as f64;
        let lagging = peer_speed as f64 > speed * 6. && remaining > speed * 2.;
        let stalled = last_progress.elapsed() >= Duration::from_secs(8);
        if lagging || stalled {
            break Err(Slow.into());
        }
    };
    if result.is_err() {
        rate.progress
            .received
            .fetch_sub(received.load(Relaxed), Relaxed);
    }
    result
}

// 核对时最多并行两段，返回一段立刻与磁盘逐字节比较。任何失败都不会切换清单。
async fn verify_saved(
    pieces: &mut Pieces,
    client: &Client,
    version: &Arc<Version>,
    rate: &Arc<Rate>,
    site: &Arc<Origin>,
) -> Result<()> {
    let indices = pieces.completed()?;
    let mut cursor = 0;
    let max_blocks = (crate::RANGE_BYTES / version.block_bytes) as usize;
    let mut requests = JoinSet::new();
    while cursor < indices.len() || !requests.is_empty() {
        let requested = rate.controls.borrow().connections;
        let lanes = version
            .validator
            .lanes(Rate::lanes(requested, rate.ceiling()).min(2));
        while cursor < indices.len() && requests.len() < lanes {
            let index = indices[cursor];
            let mut count = 1;
            while count < max_blocks && indices.get(cursor + count) == Some(&(index + count as u64))
            {
                count += 1;
            }
            cursor += count;
            let (client, version, rate) = (client.clone(), version.clone(), rate.clone());
            let site = site.clone();
            requests.spawn(async move {
                let data =
                    http::reference_range(&client, &version, index, count, &rate, &site).await?;
                anyhow::Ok((index, data))
            });
        }
        if let Some(result) = requests.join_next().await {
            let (index, data) = result??;
            pieces.verify(index, &data, version)?;
            rate.progress
                .checked_bytes
                .fetch_add(data.len() as u64, Relaxed);
        }
    }
    Ok(())
}

pub(crate) async fn segmented(
    target: Arc<Target>,
    previous: Option<crate::storage::Checkpoint>,
    client: Client,
    mut version: Version,
    rate: Arc<Rate>,
    ramp: bool,
    renew: bool,
    allow_html: bool,
) -> Result<Option<u64>> {
    let old_version = previous.as_ref().map(|c| &c.version);
    if let Some(old) = old_version {
        // 块号只对创建时的布局有意义，调速或更新地址都不能改变历史块的边界。
        version.block_bytes = old.block_bytes;
        ensure!(old == &version || renew, crate::Issue::Version);
        ensure!(
            old.length == version.length,
            tr(
                "新文件大小或分块方式不同，已保留原链接和断点",
                "Size or block layout changed. Original link and progress kept."
            )
        );
    } else {
        version.block_bytes = rate.initial_block_bytes();
    }
    let existing = old_version.is_some();
    let changed = old_version.is_some_and(|old| old != &version);
    let verify = old_version
        .is_some_and(|old| old.resolved != version.resolved || old.validator != version.validator);
    let mut pieces = Pieces::open(&target, &version, previous)?;
    let site = match &rate.global {
        Some(shared) => shared.origins.get(
            reqwest::Url::parse(&version.resolved)?
                .origin()
                .ascii_serialization(),
        ),
        None => Arc::new(Origin::default()),
    };
    let version = Arc::new(version);
    let progress = &rate.progress;
    let block_count = version.length.div_ceil(version.block_bytes) as usize;
    progress.blocks.start(block_count, Some(&pieces.missing));
    progress.total.store(version.length, Relaxed);
    progress.resumable.store(true, Relaxed);
    progress.saved.store(pieces.saved, Relaxed);
    progress.received.store(pieces.saved, Relaxed);
    if changed {
        // 相同 ETag 在不同 URL 间没有全局含义。先只读核对每个已存块，再切换清单。
        if verify {
            progress.checking.store(true, Relaxed);
            let verify = verify_saved(&mut pieces, &client, &version, &rate, &site);
            if crate::while_running(&rate.controls, verify)
                .await?
                .is_none()
            {
                return Ok(None);
            }
            progress.checking.store(false, Relaxed);
        }
        target.write_version(&version)?;
    }
    // 新地址无可核对的历史块时，仅凭探测结果不能改写下载记录。
    if existing {
        progress.accepted.store(true, Relaxed);
    }
    let mut missing = std::mem::take(&mut pieces.missing);
    if !missing.is_empty() {
        let (writes, receiver) = mpsc::channel(4);
        let writer = disk::start(
            target.clone(),
            pieces,
            version.clone(),
            progress.clone(),
            receiver,
        );
        let network = receive_ranges(
            &mut missing,
            client,
            &version,
            &rate,
            site,
            writes,
            ramp,
            allow_html,
            renew && !existing,
        );
        let result = crate::while_running(&rate.controls, network).await;
        // 网络停止后等最后一批断点写完。磁盘错误优先于通道关闭或暂停信号。
        pieces = writer.await??;
        if renew && !existing && pieces.saved == 0 && !matches!(result, Ok(Some(()))) {
            // 当次换链未提交任何数据。释放文件句柄后，持锁再次检查，只清理有效的空记录。
            drop(pieces);
            target.recover()?;
            progress.resumable.store(false, Relaxed);
            return result.map(|_| None);
        }
        if result?.is_none() {
            return Ok(None);
        }
        pieces.missing = missing;
    }
    pieces.publish(&target, version.length)?;
    Ok(Some(version.length))
}

async fn receive_ranges(
    missing: &mut Vec<u64>,
    client: Client,
    version: &Arc<Version>,
    rate: &Arc<Rate>,
    site: Arc<Origin>,
    writes: mpsc::Sender<disk::Write>,
    ramp: bool,
    allow_html: bool,
    mut confirm_first: bool,
) -> Result<()> {
    let progress = &rate.progress;
    let block_count = version.length.div_ceil(version.block_bytes) as usize;
    let mut settings = rate.controls.clone();
    let mut requests = JoinSet::new();
    let mut adaptive = ramp.then(|| {
        let requested = settings.borrow().connections;
        let ceiling = rate.ceiling();
        let limit = version.validator.lanes(Rate::lanes(requested, ceiling));
        Adaptive::new(Instant::now(), limit, ceiling)
    });
    let mut scheduler = Scheduler::new(version.block_bytes);
    let (peer_tx, peer) = watch::channel(None);

    loop {
        let requested = settings.borrow_and_update().connections;
        let ceiling = rate.ceiling();
        let desired = version.validator.lanes(Rate::lanes(requested, ceiling));
        let now = Instant::now();
        let (slots, sample_at) = if let Some(control) = &mut adaptive {
            control.update(
                now,
                progress.received.load(Relaxed),
                desired.min(scheduler.capacity()),
                ceiling,
                requests.len(),
                missing.len() as u64 * version.block_bytes,
            )
        } else {
            (desired, None)
        };
        // 限速约束在途数据量，仍可按实测速度合并连续块，减少高延迟网络的请求开销。
        let range_budget = if block_count < 8 {
            version.block_bytes
        } else {
            ceiling.map_or(crate::RANGE_BYTES, |cap| cap / (2 * slots as u64))
        };
        // 无断点换链先验证偏移 0 的正文，再开放其余通道，避免其他块抢先绑定错误来源。
        let available = if confirm_first { 1 } else { slots };
        while let Some((lane, job)) =
            scheduler.assign(missing, available, requests.len(), range_budget, now)
        {
            let (client, v, rate, writes, peer) = (
                client.clone(),
                version.clone(),
                rate.clone(),
                writes.clone(),
                peer.clone(),
            );
            let status = if job.attempt == 0 {
                crate::Block::Active
            } else {
                crate::Block::Retrying
            };
            progress.blocks.mark(job.index as usize, job.count, status);
            let site = site.clone();
            requests.spawn(async move {
                // 等待同站点的名额和退让窗口不计入响应耗时。
                let _permit = site.enter().await;
                let result =
                    stream_range(&client, &v, job, &rate, &writes, &peer, allow_html).await;
                if let Err(error) = &result
                    && http::congestion(error)
                    && let Some(delay) = http::retry_delay(error, job.attempt)
                {
                    site.defer(delay);
                }
                (lane, job, result)
            });
        }
        progress.active.store(requests.len(), Relaxed);
        let retry_at = scheduler.next_retry();
        if requests.is_empty() && retry_at.is_none() {
            break;
        }
        // 等待到下一次可派发时间。已到期但没有空位时，等在途请求结束。
        let wake = retry_at
            .filter(|t| *t > now)
            .into_iter()
            .chain(sample_at)
            .min();
        let first = tokio::select! {
            Some(first) = requests.join_next() => first?,
            _ = writes.closed() => anyhow::bail!(tr("磁盘写入已停止", "Disk writer stopped")),
            _ = time::sleep_until(wake.unwrap_or(now)), if wake.is_some() => continue,
            Ok(()) = settings.changed() => continue,
        };
        let mut finished = vec![first];
        while let Some(next) = requests.try_join_next() {
            finished.push(next?);
        }
        let mut failure = None;
        for (lane, job, result) in finished {
            let now = Instant::now();
            match result {
                Ok((bytes, elapsed, headers)) => {
                    confirm_first = false;
                    if let Some(control) = &mut adaptive {
                        control.response(headers);
                    }
                    let speed = scheduler.complete(lane, bytes, elapsed, now);
                    peer_tx.send_replace(Some((now, speed)));
                }
                Err(error) => {
                    let slow = error.is::<Slow>();
                    let busy = http::congestion(&error);
                    let delay = if slow {
                        Some(Duration::ZERO)
                    } else {
                        http::retry_delay(&error, job.attempt)
                    };
                    if let Some(delay) = delay {
                        if slow {
                            progress.slow_replacements.fetch_add(1, Relaxed);
                        }
                        if busy {
                            progress.congestion_events.fetch_add(1, Relaxed);
                        }
                        progress.retries.fetch_add(1, Relaxed);
                        progress
                            .blocks
                            .mark(job.index as usize, job.count, crate::Block::Retrying);
                        scheduler.retry(lane, job, delay, busy, now);
                        if let Some(control) = &mut adaptive {
                            control.retry(now, delay, busy, scheduler.capacity());
                        }
                    } else {
                        progress
                            .blocks
                            .mark(job.index as usize, job.count, crate::Block::Failed);
                        failure = Some(error);
                    }
                }
            }
        }
        if let Some(err) = failure {
            return Err(err);
        }
    }
    if let Some(control) = adaptive {
        let _ = progress.connection_stats.set(control.stats);
    }
    Ok(())
}

pub(crate) async fn single(
    target: &Target,
    mut response: Response,
    rate: Arc<Rate>,
    allow_html: bool,
) -> Result<u64> {
    let mut file = target.stream_file()?;
    let mut buffered = std::io::BufWriter::with_capacity(STAGING, &mut file);
    let size = response.content_length();
    if let Some(size) = size {
        crate::space::check(&target.work, size, None)?;
    }
    let mut prefix = Vec::new();
    let progress = &rate.progress;
    progress.total.store(size.unwrap_or_default(), Relaxed);
    progress.active.store(1, Relaxed);
    let mut written = 0u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        if !allow_html && prefix.len() < crate::metadata::PREFIX_BYTES {
            prefix.extend_from_slice(
                &chunk[..chunk
                    .len()
                    .min(crate::metadata::PREFIX_BYTES - prefix.len())],
            );
            crate::metadata::check_prefix(&prefix)?;
        }
        rate.consume(chunk.len()).await;
        buffered.write_all(&chunk)?;
        written += chunk.len() as u64;
    }
    ensure!(
        size.is_none_or(|n| n == written),
        tr("单流文件长度不符", "Unexpected file size")
    );
    buffered.flush()?;
    drop(buffered);
    file.as_file().sync_all()?;
    file.persist_noclobber(&target.output)?;
    // 单流缺少可验证的分段版本，正文验证和最终保存都成功后才替换历史链接。
    progress.accepted.store(true, Relaxed);
    progress.saved.store(written, Relaxed);
    Ok(written)
}
