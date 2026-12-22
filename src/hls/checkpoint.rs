//! 点播断点。媒体清单仅在首次保存或成功换链时写入，正常提交只更新小型前缀记录。
use crate::{Block, CheckpointInfo, Issue, Progress, locale::tr, storage::Target};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::atomic::Ordering::{Relaxed, Release},
};
use tempfile::{NamedTempFile, TempPath};

#[derive(Serialize, Deserialize, PartialEq)]
pub(super) struct Manifest {
    pub source: String,
    pub resolved: String,
    pub etag: Option<String>,
    pub modified: Option<String>,
    pub sequence: u64,
    pub parts: Vec<(String, f32)>,
}

impl Manifest {
    pub fn same_timeline(&self, other: &Self) -> bool {
        self.sequence == other.sequence
            && self.parts.len() == other.parts.len()
            && self.parts.iter().zip(&other.parts).all(|(a, b)| a.1 == b.1)
    }
}

#[derive(Serialize, Deserialize, Default, Clone, Copy)]
struct Prefix {
    count: usize,
    bytes: u64,
}

pub(super) struct Checkpoint {
    pub manifest: Manifest,
    prefix: Prefix,
    // 仅保存还不能并入前缀的片，序号和长度随临时文件原子重命名同时提交。
    ready: BTreeMap<usize, u64>,
}

pub(crate) fn has_checkpoint(work: &Path) -> Result<bool> {
    Ok(work.join("hls.json").try_exists()?
        || work.join("hls.done").try_exists()?
        || work.join("hls.ts").try_exists()?)
}

pub(crate) fn inspect(work: &Path) -> Result<Option<CheckpointInfo>> {
    let Some(state) = Checkpoint::read(work, false)? else {
        return Ok(None);
    };
    let count = state.manifest.parts.len();
    let saved = state.saved();
    Ok(Some(CheckpointInfo {
        saved,
        total: if state.done() == count { saved } else { 0 },
        media: Some((state.done(), count)),
        source: state.manifest.source,
        resolved: state.manifest.resolved,
        may_restart: false,
    }))
}

fn bad_state() -> &'static str {
    tr(
        "点播断点不完整，已保留原进度，请另存",
        "Incomplete media checkpoint. Progress kept. Save a copy.",
    )
}

fn spool(work: &Path, i: usize, size: u64) -> PathBuf {
    work.join(format!("hls-part-{i}-{size}.ts"))
}

pub(crate) const STAGING: &str = ".boltflow-hls.tmp";

// 只识别当前清单范围内、名称和长度都与落盘格式一致的独立分片。
pub(crate) fn remove_spooled_parts(work: &Path) -> Result<()> {
    let manifest: Manifest =
        serde_json::from_reader(BufReader::new(File::open(work.join("hls.json"))?))?;
    for entry in fs::read_dir(work)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((index, size)) = name
            .to_str()
            .and_then(|s| s.strip_prefix("hls-part-"))
            .and_then(|s| s.strip_suffix(".ts"))
            .and_then(|s| s.split_once('-'))
        else {
            continue;
        };
        let (Ok(index), Ok(size)) = (index.parse::<usize>(), size.parse::<u64>()) else {
            continue;
        };
        if index < manifest.parts.len()
            && size > 0
            && size % 188 == 0
            && entry.path() == spool(work, index, size)
            && entry.file_type()?.is_file()
            && entry.metadata()?.len() == size
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn stage(work: &Path) -> Result<NamedTempFile> {
    Ok(tempfile::Builder::new()
        .prefix(STAGING)
        .rand_bytes(0)
        .tempfile_in(work)?)
}

fn write_json(work: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut temp = stage(work)?;
    serde_json::to_writer(&mut temp, value)?;
    temp.as_file().sync_all()?;
    temp.persist(work.join(name))?;
    Ok(())
}

impl Checkpoint {
    pub fn new(manifest: Manifest) -> Self {
        Self {
            manifest,
            prefix: Prefix::default(),
            ready: BTreeMap::new(),
        }
    }

    pub fn load(target: &Target) -> Result<Option<Self>> {
        let work = &target.work;
        // 只有调度器在独占锁内使用这个中间文件，尚未原子重命名的内容不能复用。
        if work.join(STAGING).try_exists()? {
            fs::remove_file(work.join(STAGING))?;
        }
        Self::read(work, true)
    }

    fn read(work: &Path, cleanup: bool) -> Result<Option<Self>> {
        if !has_checkpoint(work)? {
            for entry in fs::read_dir(work)? {
                ensure!(
                    !entry?
                        .file_name()
                        .to_string_lossy()
                        .starts_with("hls-part-"),
                    bad_state()
                );
            }
            return Ok(None);
        }
        let manifest: Manifest =
            serde_json::from_reader(BufReader::new(File::open(work.join("hls.json"))?))?;
        let count = manifest.parts.len();
        ensure!(count > 0, bad_state());
        let done = work.join("hls.done");
        let merged = work.join("hls.ts");
        let prefix: Prefix = if done.try_exists()? {
            serde_json::from_reader(File::open(&done)?)?
        } else {
            ensure!(!merged.try_exists()?, bad_state());
            Prefix::default()
        };
        ensure!(
            prefix.count <= count
                && prefix.bytes % 188 == 0
                && (prefix.count == 0) == (prefix.bytes == 0)
                && prefix.bytes / 188 >= prefix.count as u64,
            bad_state()
        );
        if prefix.bytes != 0 {
            ensure!(fs::metadata(&merged)?.len() >= prefix.bytes, bad_state());
        }
        let mut ready = BTreeMap::new();
        for entry in fs::read_dir(work)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(stem) = name
                .strip_prefix("hls-part-")
                .and_then(|v| v.strip_suffix(".ts"))
            else {
                continue;
            };
            let Some((index, size)) = stem.split_once('-') else {
                continue;
            };
            let (index, size) = (index.parse::<usize>()?, size.parse::<u64>()?);
            ensure!(
                index < count
                    && size > 0
                    && size % 188 == 0
                    && entry.metadata()?.len() == size
                    && spool(work, index, size) == entry.path(),
                bad_state()
            );
            if index >= prefix.count {
                ensure!(
                    index > prefix.count && ready.insert(index, size).is_none(),
                    bad_state()
                );
            } else if cleanup {
                // 若在提交前缀后、移除已合并片之前退出，重启时回收该副本。
                fs::remove_file(entry.path())?;
            }
        }
        let state = Self {
            manifest,
            prefix,
            ready,
        };
        Ok((state.done() > 0).then_some(state))
    }

    pub fn next(&self) -> usize {
        self.prefix.count
    }
    pub fn done(&self) -> usize {
        self.prefix.count + self.ready.len()
    }
    pub fn contains(&self, i: usize) -> bool {
        i < self.prefix.count || self.ready.contains_key(&i)
    }
    fn saved(&self) -> u64 {
        self.prefix.bytes + self.ready.values().sum::<u64>()
    }

    pub fn restore(&self, stats: &Progress) {
        stats.resumable.store(true, Relaxed);
        stats
            .media_segments
            .store(self.manifest.parts.len(), Relaxed);
        stats.blocks.start(self.manifest.parts.len(), None);
        stats.blocks.mark(0, self.prefix.count, Block::Saved);
        for &i in self.ready.keys() {
            stats.blocks.mark(i, 1, Block::Saved);
        }
        stats.media_done.store(self.done(), Relaxed);
        stats.saved.store(self.saved(), Relaxed);
        stats.received.store(self.saved(), Relaxed);
    }

    pub fn replace_manifest(&mut self, work: &Path, new: Manifest) -> Result<()> {
        write_json(work, "hls.json", &new)?;
        self.manifest = new;
        Ok(())
    }

    // 显式换链时按已保存的分片逐字节比对。串行读前缀，乱序片各自从头读取。
    pub async fn verify(
        &self,
        work: &Path,
        new: &Manifest,
        client: &reqwest::Client,
        rate: &crate::Rate,
    ) -> Result<()> {
        let base = reqwest::Url::parse(&new.resolved)?;
        let mut merged = if self.prefix.count > 0 {
            Some(File::open(work.join("hls.ts"))?)
        } else {
            None
        };
        let mut checked = 0;
        let mut remote = vec![0u8; 64 * 1024];
        let mut local = vec![0u8; remote.len()];
        for i in (0..self.prefix.count).chain(self.ready.keys().copied()) {
            let url = super::resolve(&base, &new.parts[i].0)?;
            let mut incoming =
                crate::http::retry(&rate.progress, || super::part(client, &url, work, rate))
                    .await?;
            let size = incoming.metadata()?.len();
            let mut temp;
            let source = if let Some(&len) = self.ready.get(&i) {
                ensure!(size == len, Issue::Version);
                temp = File::open(spool(work, i, len))?;
                &mut temp
            } else {
                checked += size;
                ensure!(checked <= self.prefix.bytes, Issue::Version);
                merged.as_mut().unwrap()
            };
            loop {
                let n = incoming.read(&mut remote)?;
                if n == 0 {
                    break;
                }
                source.read_exact(&mut local[..n])?;
                ensure!(remote[..n] == local[..n], Issue::Version);
            }
            rate.progress.checked_bytes.fetch_add(size, Relaxed);
        }
        ensure!(checked == self.prefix.bytes, Issue::Version);
        Ok(())
    }

    // 合并时中断可能留下多片的副本。清单核对成功后先回收空间，再接收缺片。
    pub fn discard_uncommitted_tail(&self, work: &Path) -> Result<()> {
        let path = work.join("hls.ts");
        if self.prefix.bytes == 0 && !path.try_exists()? {
            return Ok(());
        }
        let len = fs::metadata(&path)?.len();
        ensure!(len >= self.prefix.bytes, bad_state());
        if len > self.prefix.bytes {
            File::options()
                .write(true)
                .open(path)?
                .set_len(self.prefix.bytes)?;
        }
        Ok(())
    }

    pub fn commit(
        &mut self,
        work: &Path,
        i: usize,
        mut part: File,
        stats: &Progress,
    ) -> Result<()> {
        if self.done() == 0 {
            write_json(work, "hls.json", &self.manifest)?;
            write_json(work, "hls.done", &self.prefix)?;
        }
        if i != self.prefix.count {
            let mut temp = stage(work)?;
            let size = std::io::copy(&mut part, &mut temp)?;
            temp.as_file().sync_all()?;
            temp.persist_noclobber(spool(work, i, size))?;
            self.ready.insert(i, size);
        } else {
            let mut merged = File::options()
                .write(true)
                .create(true)
                .truncate(false)
                .open(work.join("hls.ts"))?;
            ensure!(merged.metadata()?.len() == self.prefix.bytes, bad_state());
            merged.seek(SeekFrom::Start(self.prefix.bytes))?;
            let mut prefix = self.prefix;
            prefix.bytes += std::io::copy(&mut part, &mut merged)?;
            drop(part);
            prefix.count += 1;
            while let Some(&size) = self.ready.get(&prefix.count) {
                let mut source = File::open(spool(work, prefix.count, size))?;
                ensure!(
                    std::io::copy(&mut source, &mut merged)? == size,
                    bad_state()
                );
                prefix.count += 1;
                prefix.bytes += size;
            }
            merged.sync_all()?;
            write_json(work, "hls.done", &prefix)?;
            for index in i + 1..prefix.count {
                if let Some(size) = self.ready.remove(&index) {
                    let _ = fs::remove_file(spool(work, index, size));
                }
            }
            self.prefix = prefix;
        }
        stats.blocks.mark(i, 1, Block::Saved);
        stats.media_done.store(self.done(), Relaxed);
        stats.saved.store(self.saved(), Relaxed);
        stats.checkpoints.fetch_add(1, Relaxed);
        stats.accepted.store(true, Release);
        Ok(())
    }

    pub fn publish(&self, target: &Target, stats: &Progress) -> Result<u64> {
        ensure!(self.prefix.count == self.manifest.parts.len(), bad_state());
        let path = target.work.join("hls.ts");
        let file = File::options().write(true).open(&path)?;
        ensure!(file.metadata()?.len() == self.prefix.bytes, bad_state());
        file.sync_all()?;
        drop(file);
        let mut temp = TempPath::try_from_path(path)?;
        temp.disable_cleanup(true);
        temp.persist_noclobber(&target.output)?;
        let _ = fs::remove_file(target.work.join("hls.done"));
        let _ = fs::remove_file(target.work.join("hls.json"));
        stats.total.store(self.prefix.bytes, Relaxed);
        stats.accepted.store(true, Release);
        Ok(self.prefix.bytes)
    }
}
