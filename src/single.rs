//! 首次返回完整 200 且有强 ETag 和已知长度的单流。只复用已同步的连续前缀。
use crate::{
    CheckpointInfo, Issue, Progress, Rate, http,
    locale::tr,
    metadata,
    storage::{STREAM_TEMP, Target},
};
use anyhow::{Context, Result, ensure};
use reqwest::{
    Client, Response, StatusCode, Url,
    header::{CONTENT_RANGE, IF_RANGE, RANGE},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{
        Arc,
        atomic::Ordering::{Relaxed, Release},
    },
    time::{Duration, Instant},
};
use tempfile::{NamedTempFile, TempPath};

pub(crate) const MANIFEST: &str = "stream.json";
pub(crate) const DATA: &str = "stream.bin";
const SYNC_BYTES: u64 = 4 * 1024 * 1024;
const SYNC_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Serialize, Deserialize)]
struct Prefix {
    source: String,
    resolved: String,
    etag: String,
    total: u64,
    saved: u64,
    may_restart: bool,
}

fn invalid() -> &'static str {
    tr(
        "单流断点不完整，原文件已保留",
        "Incomplete single-stream checkpoint. Files kept.",
    )
}

pub(crate) fn has_checkpoint(work: &Path) -> Result<bool> {
    let present = work.join(MANIFEST).try_exists()?;
    let published = work.join(DATA).try_exists()?;
    ensure!(
        present == published || (present && work.join(STREAM_TEMP).try_exists()?),
        invalid()
    );
    Ok(present)
}

// 首次提交的清单已写入，但临时正文还没有改名。只在目录已持锁时完成提交。
pub(crate) fn finish_interrupted(work: &Path) -> Result<()> {
    if !work.join(MANIFEST).try_exists()? || work.join(DATA).try_exists()? {
        return Ok(());
    }
    Prefix::load(work)?;
    let mut temp = TempPath::try_from_path(work.join(STREAM_TEMP))?;
    temp.disable_cleanup(true);
    temp.persist_noclobber(work.join(DATA))?;
    Ok(())
}

impl Prefix {
    fn load(work: &Path) -> Result<Self> {
        let old: Self =
            serde_json::from_reader(File::open(work.join(MANIFEST))?).context(invalid())?;
        let data = if work.join(DATA).try_exists()? {
            fs::metadata(work.join(DATA))?
        } else {
            let temp = fs::metadata(work.join(STREAM_TEMP)).context(invalid())?;
            ensure!(temp.len() == old.saved, invalid());
            temp
        };
        let tag = old.etag.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
        ensure!(
            data.is_file()
                && old.saved > 0
                && old.saved <= data.len()
                && data.len() <= old.total
                && tag.is_some_and(|v| !v.contains('"'))
                && [&old.source, &old.resolved].iter().all(|v| {
                    Url::parse(v).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
                }),
            invalid()
        );
        Ok(old)
    }

    fn store(&self, work: &Path) -> Result<()> {
        let mut tmp = NamedTempFile::new_in(work)?;
        serde_json::to_writer(&mut tmp, self)?;
        tmp.as_file().sync_all()?;
        tmp.persist(work.join(MANIFEST))?;
        Ok(())
    }

    fn restore(&self, stats: &Progress) {
        stats.total.store(self.total, Relaxed);
        stats.saved.store(self.saved, Relaxed);
        stats.received.store(self.saved, Relaxed);
        stats.resumable.store(true, Relaxed);
        stats.may_restart.store(self.may_restart, Relaxed);
    }
}

pub(crate) fn inspect(work: &Path) -> Result<Option<CheckpointInfo>> {
    if !has_checkpoint(work)? {
        return Ok(None);
    }
    let old = Prefix::load(work)?;
    Ok(Some(CheckpointInfo {
        source: old.source,
        resolved: old.resolved,
        saved: old.saved,
        total: old.total,
        media: None,
        may_restart: old.may_restart,
    }))
}

fn publish(target: &Target) -> Result<()> {
    let mut data = TempPath::try_from_path(target.work.join(DATA))?;
    data.disable_cleanup(true);
    data.persist_noclobber(&target.output)?;
    let _ = fs::remove_file(target.work.join(MANIFEST));
    Ok(())
}

// 普通继续要求原始地址、实际地址和强版本全部一致。显式换链必须从头核对。
fn validate(response: &Response, url: &Url, old: Option<&Prefix>, renew: bool) -> Result<Prefix> {
    http::check_encoding(response)?;
    http::check_full_response(response)?;
    let tag = http::strong_etag(response).context(Issue::Version)?;
    let size = response.content_length();
    let partial = response.status() == StatusCode::PARTIAL_CONTENT;
    let saved = old.map_or(0, |p| p.saved);
    // 分块传输可省略 Content-Length。续传使用旧清单总长，首次下载仍需服务端声明长度。
    let total = old.map(|p| p.total).or(size).context(Issue::Version)?;
    if let Some(old) = old {
        ensure!(
            renew
                || (old.source == url.as_str()
                    && old.resolved == response.url().as_str()
                    && old.etag == tag),
            Issue::Version
        );
    }
    if partial {
        ensure!(
            !renew && saved > 0 && saved < total && size.is_none_or(|n| n == total - saved),
            Issue::Version
        );
        let expected = format!("bytes {saved}-{}/{total}", total - 1);
        ensure!(
            response
                .headers()
                .get(CONTENT_RANGE)
                .is_some_and(|v| v == expected.as_str()),
            Issue::Version
        );
    } else {
        ensure!(
            response.status() == StatusCode::OK
                && total > 0
                && size.is_none_or(|n| n == total)
                && (!renew || size.is_some()),
            Issue::Version
        );
    }
    Ok(Prefix {
        source: url.to_string(),
        resolved: response.url().to_string(),
        etag: tag.to_owned(),
        total,
        saved,
        may_restart: !partial,
    })
}

struct Writer {
    data: BufWriter<File>,
    staging: Option<TempPath>,
    record: Prefix,
    written: u64,
}

impl Writer {
    fn new(target: &Target, record: Prefix) -> Result<Self> {
        let (data, staging) = if record.saved == 0 {
            crate::space::check(&target.work, record.total, None)?;
            let (file, path) = target.stream_file()?.into_parts();
            (file, Some(path))
        } else {
            let mut file = File::options().write(true).open(target.work.join(DATA))?;
            crate::space::check(&target.work, record.total, Some(&file))?;
            // 非正常退出可能留下比清单更长的尾部。只从已提交的位置开始覆盖。
            file.seek(SeekFrom::Start(record.saved))?;
            (file, None)
        };
        Ok(Self {
            data: BufWriter::with_capacity(256 * 1024, data),
            staging,
            written: record.saved,
            record,
        })
    }

    fn commit(&mut self, work: &Path, stats: &Progress) -> Result<()> {
        self.data.flush()?;
        self.data.get_ref().sync_all()?;
        self.record.saved = self.written;
        self.record.store(work)?;
        if let Some(mut path) = self.staging.take() {
            // 若改名失败，保留已同步且有清单的临时文件，供下次持锁时恢复。
            path.disable_cleanup(true);
            path.persist_noclobber(work.join(DATA))?;
        }
        stats.saved.store(self.written, Relaxed);
        stats.accepted.store(true, Release);
        stats.checkpoints.fetch_add(1, Relaxed);
        Ok(())
    }

    async fn receive(
        &mut self,
        target: &Target,
        mut response: Response,
        rate: &Rate,
    ) -> Result<()> {
        let mut compare = if self.record.may_restart && self.record.saved > 0 {
            rate.progress.checking.store(true, Relaxed);
            Some(File::open(target.work.join(DATA))?)
        } else {
            None
        };
        let mut offset = if compare.is_some() { 0 } else { self.written };
        let allow_html = metadata::check_type(&response, metadata::is_html(&target.output))?;
        let mut prefix = Vec::new();
        let mut scratch = Vec::new();
        let mut last = Instant::now();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            ensure!(
                (chunk.len() as u64) <= self.record.total - offset,
                Issue::Version
            );
            if !allow_html && offset < metadata::PREFIX_BYTES as u64 {
                prefix.extend_from_slice(
                    &chunk[..chunk.len().min(metadata::PREFIX_BYTES - prefix.len())],
                );
                metadata::check_prefix(&prefix)?;
            }
            let mut bytes = chunk.as_ref();
            // 服务器忽略 Range 时，复用当前 200 响应。前缀计入带宽预算，不计入新增进度。
            if let Some(disk) = &mut compare {
                let n = (self.written - offset).min(bytes.len() as u64) as usize;
                rate.consume(n).await;
                for part in bytes[..n].chunks(64 * 1024) {
                    scratch.resize(part.len(), 0);
                    disk.read_exact(&mut scratch)?;
                    ensure!(scratch == part, Issue::Version);
                }
                offset += n as u64;
                rate.progress.checked_bytes.store(offset, Relaxed);
                bytes = &bytes[n..];
                if offset == self.written {
                    compare = None;
                    rate.progress.checking.store(false, Relaxed);
                }
            }
            if !bytes.is_empty() {
                rate.consume(bytes.len()).await;
                self.data.write_all(bytes)?;
                self.written += bytes.len() as u64;
                offset += bytes.len() as u64;
                if self.written < self.record.total
                    && self.written >= metadata::PREFIX_BYTES as u64
                    && (self.written - self.record.saved >= SYNC_BYTES
                        || last.elapsed() >= SYNC_INTERVAL)
                {
                    self.commit(&target.work, &rate.progress)?;
                    last = Instant::now();
                }
            }
        }
        ensure!(
            offset == self.record.total && self.written == self.record.total,
            Issue::Version
        );
        Ok(())
    }
}

pub(crate) async fn download(
    target: &Target,
    client: Client,
    url: Url,
    rate: Arc<Rate>,
    renew: bool,
    mut initial: Option<Response>,
) -> Result<Option<u64>> {
    let stats = &rate.progress;
    let mut attempt = 0;
    loop {
        // 已核对并接纳的新链接直接按偏移重试，尚未通过核对的链接必须继续从头比对。
        let check_link = renew && !stats.accepted.load(Relaxed);
        let err = match receive_once(target, &client, &url, &rate, check_link, initial.take()).await
        {
            Ok(done) => return Ok(done),
            Err(err) => err,
        };
        // 请求与正文共用一次重试预算。暂停、版本变化和磁盘错误不会重发网络请求。
        let Some(delay) = http::retry_delay(&err, attempt) else {
            return Err(err);
        };
        attempt += 1;
        stats.retries.fetch_add(1, Relaxed);
        stats.active.store(0, Relaxed);
        stats.checking.store(false, Relaxed);
        stats.checked_bytes.store(0, Relaxed);
        stats.received.store(stats.saved.load(Relaxed), Relaxed);
        let mut controls = rate.controls.clone();
        tokio::select! {
            biased;
            Ok(_) = controls.wait_for(|s| s.paused) => return Ok(None),
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

async fn receive_once(
    target: &Target,
    client: &Client,
    url: &Url,
    rate: &Rate,
    renew: bool,
    initial: Option<Response>,
) -> Result<Option<u64>> {
    let stats = &rate.progress;
    let old = if initial.is_none() && has_checkpoint(&target.work)? {
        let old = Prefix::load(&target.work)?;
        ensure!(renew || old.source == url.as_str(), Issue::Version);
        old.restore(stats);
        if !renew && old.saved == old.total {
            if rate.controls.borrow().paused {
                return Ok(None);
            }
            publish(target)?;
            return Ok(Some(old.total));
        }
        Some(old)
    } else {
        None
    };
    let response = if let Some(response) = initial {
        response
    } else {
        let mut request = client.get(url.clone());
        if !renew && let Some(old) = &old {
            request = request
                .header(RANGE, format!("bytes={}-", old.saved))
                .header(IF_RANGE, &old.etag);
        }
        let Some(response) = crate::while_running(&rate.controls, http::send(request)).await?
        else {
            return Ok(None);
        };
        response
    };
    let record = validate(&response, url, old.as_ref(), renew)?;
    record.restore(stats);
    stats.active.store(1, Relaxed);
    let mut writer = Writer::new(target, record)?;
    let result = crate::while_running(&rate.controls, writer.receive(target, response, rate)).await;
    if !matches!(result, Ok(Some(()))) {
        // 正常 EOF 却与声明区间不符或正文超长时，撤回本次响应的所有追加。
        // 先恢复清单，再截去尾部，避免中途退出时清单指向已截短的数据。
        if let Some(old) = &old
            && writer.written > old.saved
            && result
                .as_ref()
                .is_err_and(|e| e.downcast_ref::<Issue>() == Some(&Issue::Version))
        {
            if writer.record.saved != old.saved {
                old.store(&target.work)?;
            }
            old.restore(stats);
            let (file, _) = writer.data.into_parts();
            file.set_len(old.saved)?;
            return result.map(|_| None);
        }
        // 用户暂停或网络中断：只提交已通过头部检查的部分，整文件必须等到正常 EOF。
        if (result.is_ok() || result.as_ref().is_err_and(|err| err.is::<reqwest::Error>()))
            && writer.written > writer.record.saved
            && writer.written < writer.record.total
            && writer.written >= metadata::PREFIX_BYTES as u64
        {
            writer.commit(&target.work, stats)?;
        }
        return result.map(|_| None);
    }
    writer.commit(&target.work, stats)?;
    let size = writer.written;
    drop(writer);
    publish(target)?;
    Ok(Some(size))
}
