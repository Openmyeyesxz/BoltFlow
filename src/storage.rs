//! 在目标目录旁保存任务。清单绑定资源版本，完成位图只记录已同步到磁盘的块。
use crate::locale::tr;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use tempfile::{NamedTempFile, TempPath};

// 无法续传的单流及首次提交前的临时正文。此名称仅在持锁的任务目录中使用。
pub(crate) const STREAM_TEMP: &str = ".boltflow-stream.tmp";
// 预分配期间只有此清单。正式清单发布前不会向正文写入网络数据。
const ALLOCATING: &str = ".boltflow-allocating.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Validator {
    Etag(String),
    LastModified(String),
}

impl Validator {
    pub fn value(&self) -> &str {
        match self {
            Self::Etag(tag) | Self::LastModified(tag) => tag,
        }
    }

    pub fn lanes(&self, requested: usize) -> usize {
        match self {
            Self::Etag(_) => requested,
            Self::LastModified(_) => 1,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct Version {
    pub source: String,
    pub resolved: String,
    #[serde(flatten)]
    pub validator: Validator,
    pub length: u64,
    pub block_bytes: u64,
}

impl Version {
    pub fn range(&self, index: u64) -> (u64, u64) {
        let start = index * self.block_bytes;
        let end = start.saturating_add(self.block_bytes).min(self.length);
        (start, end) // 内部统一采用左闭右开区间
    }

    fn validate(&self) -> Result<()> {
        let valid = match &self.validator {
            Validator::Etag(tag) => tag
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .is_some_and(|s| !s.contains('"')),
            Validator::LastModified(date) => httpdate::parse_http_date(date).is_ok(),
        };
        ensure!(
            self.length > 0
                && self.block_bytes.is_power_of_two()
                && (crate::MIN_BLOCK_BYTES..=crate::BLOCK_BYTES).contains(&self.block_bytes)
                && valid
                && [&self.source, &self.resolved].iter().all(|s| {
                    reqwest::Url::parse(s).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
                }),
            tr("恢复记录损坏", "Invalid resume data")
        );
        Ok(())
    }
}

/// 只报告已经提交到磁盘的数据。预分配文件的逻辑长度不能作为下载进度。
#[derive(Debug)]
pub struct CheckpointInfo {
    pub source: String,
    pub resolved: String,
    pub saved: u64,
    pub total: u64,
    pub media: Option<(usize, usize)>,
    pub may_restart: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Ranges,
    Stream,
    Media,
}

// 三种数据布局互斥。遇到残缺或混合的目录时保留原状，不能自动接管为另一种任务。
pub(crate) fn checkpoint_kind(work: &Path) -> Result<Option<Kind>> {
    match (
        work.join("version.json").try_exists()?
            || work.join("done").try_exists()?
            || work.join("data").try_exists()?,
        crate::single::has_checkpoint(work)?,
        crate::hls::has_checkpoint(work)?,
    ) {
        (false, false, false) => Ok(None),
        (true, false, false) => Ok(Some(Kind::Ranges)),
        (false, true, false) => Ok(Some(Kind::Stream)),
        (false, false, true) => Ok(Some(Kind::Media)),
        _ => anyhow::bail!(tr(
            "断点类型冲突，原进度已保留",
            "Conflicting checkpoints. Saved progress kept."
        )),
    }
}

pub(crate) struct Checkpoint {
    pub version: Version,
    pub saved: u64,
    flags: Vec<u8>,
}

impl Checkpoint {
    fn read(work: &Path) -> Result<Option<Self>> {
        let manifest = work.join("version.json");
        let data = work.join("data");
        let done = work.join("done");
        let has_files = data.try_exists()? || done.try_exists()?;
        if !has_files && !manifest.try_exists()? {
            return Ok(None);
        }
        let version: Version = serde_json::from_reader(File::open(&manifest)?).context(tr(
            "断点清单 version.json 损坏，已保留原文件",
            "Invalid checkpoint manifest version.json. Existing files kept.",
        ))?;
        version.validate()?;
        // 预分配开始前退出可能只留下清单，没有任何已确认数据。
        if !has_files {
            return Ok(Some(Self {
                version,
                saved: 0,
                flags: Vec::new(),
            }));
        }
        let count = version.length.div_ceil(version.block_bytes);
        let mut bitmap = File::open(&done)?;
        let metadata = fs::metadata(data)?;
        ensure!(
            metadata.is_file()
                && metadata.len() == version.length
                && bitmap.metadata()?.len() == count,
            tr(
                "临时文件与恢复记录长度不匹配，已保留现场",
                "Temporary files do not match the saved progress. Files kept."
            )
        );
        let mut flags = vec![0; usize::try_from(count)?];
        bitmap.read_exact(&mut flags)?;
        let mut saved = 0;
        for (index, &flag) in flags.iter().enumerate() {
            match flag {
                0 => (),
                1 => {
                    let (start, end) = version.range(index as u64);
                    saved += end - start;
                }
                _ => anyhow::bail!(tr("恢复记录损坏", "Invalid resume data")),
            }
        }
        Ok(Some(Self {
            version,
            saved,
            flags,
        }))
    }
}

/// 队列启动和新建任务共用只读检查。其他进程还在写入时不能采用临时快照。
pub fn inspect_checkpoint(output: &Path) -> Result<Option<CheckpointInfo>> {
    let (work, exists) = locate_partial(output)?;
    if !exists {
        return Ok(None);
    }
    inspect_work(work)
}

/// 启动时只查找一次当前及旧版临时目录。没有临时目录的任务无需探测子文件。
pub fn recover_checkpoint(output: &Path) -> Result<Option<CheckpointInfo>> {
    let (work, exists) = locate_partial(output)?;
    if !exists {
        return Ok(None);
    }
    clean_work(output, &work)?;
    if !work.try_exists()? {
        return Ok(None);
    }
    inspect_work(work)
}

fn inspect_work(work: PathBuf) -> Result<Option<CheckpointInfo>> {
    let lock = File::open(work.join("lock")).context(tr(
        "临时目录已被占用，请更换输出文件名",
        "Temporary folder is in use. Choose a different file name.",
    ))?;
    lock.try_lock_shared().context(tr(
        "该目标有任务正在运行",
        "This destination is already in use",
    ))?;
    if work.join(ALLOCATING).try_exists()? && !work.join("version.json").try_exists()? {
        return Ok(None);
    }
    match checkpoint_kind(&work)? {
        Some(Kind::Stream) => return crate::single::inspect(&work),
        Some(Kind::Media) => return crate::hls::inspect(&work),
        None => return Ok(None),
        Some(Kind::Ranges) => {}
    }
    Ok(Checkpoint::read(&work)?
        .filter(|c| c.saved > 0)
        .map(|c| CheckpointInfo {
            source: c.version.source,
            resolved: c.version.resolved,
            saved: c.saved,
            total: c.version.length,
            media: None,
            may_restart: false,
        }))
}


/// 老任务沿用原来目录中的锁和位图。新任务用 BoltFlow 文件名。
pub fn partial_path(output: &Path) -> Result<PathBuf> {
    Ok(locate_partial(output)?.0)
}

fn locate_partial(output: &Path) -> Result<(PathBuf, bool)> {
    let sidecar = |suffix: &str| {
        let mut path = output.as_os_str().to_owned();
        path.push(suffix);
        PathBuf::from(path)
    };
    let current = sidecar(".boltflow.part");
    if current.try_exists()? {
        return Ok((current, true));
    }
    let previous = sidecar(".luodian.part");
    Ok(if previous.join("lock").is_file() {
        (previous, true)
    } else {
        (current, false)
    })
}

pub(crate) struct Target {
    pub output: PathBuf,
    pub work: PathBuf,
    lock: Option<File>,
}

impl Target {
    // 清理既有任务只打开原锁，不能创建目录，也不能要求成品路径不存在。
    fn lock_existing(output: &Path, work: PathBuf) -> Result<Self> {
        ensure!(
            fs::symlink_metadata(&work)?.is_dir(),
            tr("临时目录不可用", "Temporary folder unavailable")
        );
        let lock = File::options()
            .read(true)
            .write(true)
            .open(work.join("lock"))?;
        lock.try_lock()
            .context(tr("下载仍在使用临时文件", "Temporary files are in use"))?;
        Ok(Self {
            output: output.into(),
            work,
            lock: Some(lock),
        })
    }

    pub fn acquire(output: &Path) -> Result<Self> {
        ensure!(
            output.file_name().is_some(),
            tr("请输入保存文件名", "Enter a file name")
        );
        ensure!(!output.try_exists()?, crate::Issue::Exists);
        let work = partial_path(output)?;
        if let Some(parent) = work.parent() {
            fs::create_dir_all(parent)?;
        }
        if work.try_exists()? {
            ensure!(
                work.join("lock").is_file(),
                tr(
                    "临时目录已被占用，请更换输出文件名",
                    "Temporary folder is in use. Choose a different file name."
                )
            );
        } else {
            fs::create_dir(&work)?;
        }
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(work.join("lock"))?;
        lock.try_lock().context(tr(
            "该目标有任务正在运行",
            "This destination is already in use",
        ))?;
        discard_preallocation(&work)?;
        // 先锁定目录再检查。此处返回不会触发 Target 的空目录清理，旧断点原样保留。
        // 只有清单而未创建数据文件属于首次预分配中断，可以继续初始化。
        if work.join("data").try_exists()? || work.join("done").try_exists()? {
            for part in ["version.json", "data", "done"] {
                ensure!(
                    work.join(part).is_file(),
                    crate::local_format!(
                        "断点文件 {part} 缺失或不可用，已保留进度，请恢复该文件或另存为新文件",
                        "Missing or invalid checkpoint file {part}. Restore it or choose a new output name."
                    )
                );
            }
        }
        ensure!(!output.try_exists()?, crate::Issue::Exists);
        // 异常退出时命名临时文件不会自行释放。先回收再探测，避免服务器改为支持分段后占用双份空间。
        let stream = work.join(STREAM_TEMP);
        if stream.try_exists()? && !work.join("version.json").try_exists()? {
            crate::single::finish_interrupted(&work)?;
            remove_if_present(&stream)?;
        }
        Ok(Self {
            output: output.into(),
            work,
            lock: Some(lock),
        })
    }

    pub fn has_checkpoint(&self) -> Result<bool> {
        Ok(self.work.join("version.json").try_exists()?)
    }

    pub fn recover(&self) -> Result<Option<Checkpoint>> {
        let checkpoint = Checkpoint::read(&self.work)?;
        if checkpoint.as_ref().is_some_and(|c| c.saved == 0) {
            // 这里已持有独占锁且检查过清单、长度和每一位。清除无有效块的旧绑定，
            // 让失败的新链接不会阻止改用单流或不同长度的正确文件。
            fs::rename(self.work.join("version.json"), self.work.join(ALLOCATING))?;
            discard_preallocation(&self.work)?;
            return Ok(None);
        }
        Ok(checkpoint)
    }

    pub fn write_version(&self, version: &Version) -> Result<()> {
        self.write_manifest(version, "version.json")
    }

    fn write_manifest(&self, version: &Version, name: &str) -> Result<()> {
        let mut temp = NamedTempFile::new_in(&self.work)?;
        serde_json::to_writer(&mut temp, version)?;
        temp.as_file().sync_all()?;
        temp.persist(self.work.join(name))?;
        Ok(())
    }

    // 单流不承诺可恢复，临时文件在中止后自动释放。
    pub fn stream_file(&self) -> Result<NamedTempFile> {
        ensure!(
            !self.has_checkpoint()?,
            tr(
                "服务器不再支持原来的断点，已保留进度，请另存为新文件",
                "Resume is no longer available. Progress kept. Choose a new file name."
            )
        );
        Ok(tempfile::Builder::new()
            .prefix(STREAM_TEMP)
            .rand_bytes(0)
            .tempfile_in(&self.work)?)
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

// 仅在独占锁下回收本程序尚未启用的预分配。旧版残缺断点和未知临时文件保持原样。
fn discard_preallocation(work: &Path) -> Result<()> {
    let pending = work.join(ALLOCATING);
    if !pending.try_exists()? {
        return Ok(());
    }
    ensure!(
        !work.join("version.json").try_exists()?,
        crate::Issue::Version
    );
    let version: Version = serde_json::from_reader(File::open(&pending)?)?;
    version.validate()?;
    let done = work.join("done");
    if done.try_exists()? {
        ensure!(
            fs::read(&done)?.iter().all(|v| *v == 0),
            crate::Issue::Version
        );
    }
    remove_if_present(&work.join("data"))?;
    remove_if_present(&done)?;
    remove_if_present(&pending)
}

/// 关机或异常终止时析构可能来不及执行。只清除未提交的工作文件，
/// 不读取或改写已确认的分块、连续前缀和媒体分片。
pub fn clean_interrupted(output: &Path) -> Result<()> {
    clean_work(output, &partial_path(output)?)
}

fn clean_work(output: &Path, work: &Path) -> Result<()> {
    if !work.join(STREAM_TEMP).try_exists()?
        && !work.join(crate::hls::STAGING).try_exists()?
        && !work.join(ALLOCATING).try_exists()?
    {
        return Ok(());
    }
    let target = Target::lock_existing(output, work.to_owned())?;
    discard_preallocation(&target.work)?;
    crate::single::finish_interrupted(&target.work)?;
    remove_if_present(&target.work.join(STREAM_TEMP))?;
    remove_if_present(&target.work.join(crate::hls::STAGING))
}

/// 移除任务只清理持锁目录中、来源属于该任务的下载数据。保留成品以及用户放入的其他文件。
pub fn remove_task_files(output: &Path, source: &str, pending: Option<&str>) -> Result<()> {
    let work = partial_path(output)?;
    if !work.try_exists()? {
        return Ok(());
    }
    let target = Target::lock_existing(output, work)?;
    let work = &target.work;
    let mut owner = None;
    // 即使个别分块损坏也能按清单移除。没有可核对来源的文件保持原状。
    for name in [
        "version.json",
        ALLOCATING,
        crate::single::MANIFEST,
        "hls.json",
    ] {
        let path = work.join(name);
        if !path.try_exists()? {
            continue;
        }
        #[derive(Deserialize)]
        struct Origin {
            source: String,
        }
        let origin: Origin = serde_json::from_reader(std::io::BufReader::new(File::open(&path)?))?;
        let matches = |url: &str| url.split('#').next() == Some(origin.source.as_str());
        ensure!(
            owner.is_none() && (matches(source) || pending.is_some_and(matches)),
            crate::Issue::Version
        );
        owner = Some(name);
    }
    match owner {
        Some(ALLOCATING) => discard_preallocation(work)?,
        Some("version.json") => {
            remove_if_present(&work.join("data"))?;
            remove_if_present(&work.join("done"))?;
        }
        Some(crate::single::MANIFEST) => remove_if_present(&work.join(crate::single::DATA))?,
        Some("hls.json") => {
            crate::hls::remove_spooled_parts(work)?;
            remove_if_present(&work.join("hls.ts"))?;
            remove_if_present(&work.join("hls.done"))?;
        }
        _ => {}
    }
    remove_if_present(&work.join(STREAM_TEMP))?;
    remove_if_present(&work.join(crate::hls::STAGING))?;
    if let Some(manifest) = owner {
        remove_if_present(&work.join(manifest))?;
    }
    // Target::drop 仅在只剩锁时移除空目录。
    Ok(())
}

impl Drop for Target {
    fn drop(&mut self) {
        // 旧版随机文件不能确定归属，保留原文件和锁，以便后续仍可打开此任务目录。
        if fs::read_dir(&self.work).is_ok_and(|mut entries| {
            entries.all(|entry| entry.is_ok_and(|file| file.file_name() == "lock"))
        }) {
            drop(self.lock.take());
            let _ = fs::remove_file(self.work.join("lock"));
            let _ = fs::remove_dir(&self.work);
        }
    }
}

pub(crate) struct Pieces {
    data: File,
    write_end: Option<u64>,
    bitmap: File,
    pub saved: u64,
    pub missing: Vec<u64>,
}

impl Pieces {
    pub fn open(target: &Target, version: &Version, previous: Option<Checkpoint>) -> Result<Self> {
        let size = version.length;
        let count = usize::try_from(size.div_ceil(version.block_bytes))?;
        let data_path = target.work.join("data");
        let map_path = target.work.join("done");
        let open = |path: &Path| File::options().read(true).write(true).open(path);
        let (data, bitmap, saved, missing) = match previous {
            Some(checkpoint) => {
                let data = open(&data_path)?;
                if checkpoint.saved < size {
                    crate::space::check(&target.work, size, Some(&data))?;
                }
                let missing = checkpoint
                    .flags
                    .into_iter()
                    .enumerate()
                    .rev()
                    .filter_map(|(i, flag)| (flag == 0).then_some(i as u64))
                    .collect();
                (data, open(&map_path)?, checkpoint.saved, missing)
            }
            None => {
                crate::space::check(&target.work, size, None)?;
                target.write_manifest(version, ALLOCATING)?;
                // 两个文件任一创建或扩容失败都可回滚，进程被强制终止则下次持锁回收。
                let allocate = || -> Result<(File, File)> {
                    let create = |path: &Path| {
                        File::options()
                            .read(true)
                            .write(true)
                            .create_new(true)
                            .open(path)
                    };
                    let data = create(&data_path)?;
                    data.set_len(size)?;
                    let bitmap = create(&map_path)?;
                    bitmap.set_len(count as u64)?;
                    fs::rename(
                        target.work.join(ALLOCATING),
                        target.work.join("version.json"),
                    )?;
                    Ok((data, bitmap))
                };
                let (data, bitmap) = allocate().inspect_err(|_| {
                    let _ = discard_preallocation(&target.work);
                })?;
                (data, bitmap, 0, (0..count as u64).rev().collect())
            }
        };
        Ok(Self {
            data,
            write_end: None,
            bitmap,
            saved,
            missing,
        })
    }

    pub fn completed(&mut self) -> Result<Vec<u64>> {
        self.bitmap.rewind()?;
        let mut flags = Vec::new();
        self.bitmap.read_to_end(&mut flags)?;
        Ok(flags
            .into_iter()
            .enumerate()
            .filter_map(|(i, flag)| (flag == 1).then_some(i as u64))
            .collect())
    }

    pub fn verify(&mut self, index: u64, bytes: &[u8], version: &Version) -> Result<()> {
        let (start, _) = version.range(index);
        self.data.seek(SeekFrom::Start(start))?;
        let mut existing = vec![0; bytes.len().min(256 * 1024)];
        for chunk in bytes.chunks(existing.len()) {
            let disk = &mut existing[..chunk.len()];
            self.data.read_exact(disk)?;
            ensure!(
                disk == chunk,
                tr(
                    "新链接内容与已保存分块不同，已保留原链接和断点",
                    "Content differs. Original link and saved progress kept."
                )
            );
        }
        Ok(())
    }

    // 正文按偏移流式写入，未完成或重试的区间没有完成标记，续传时会重写。
    pub fn write_pending(&mut self, offset: u64, bytes: &[u8]) -> Result<()> {
        if self.write_end != Some(offset) {
            self.data.seek(SeekFrom::Start(offset))?;
        }
        self.data.write_all(bytes)?;
        self.write_end = Some(offset + bytes.len() as u64);
        Ok(())
    }

    // 合并相邻位图更新，不跨过缺块。即使写盘被中断，位图也只会引用已同步的数据。
    pub fn checkpoint(&mut self, ranges: &mut [(u64, usize)], version: &Version) -> Result<()> {
        self.data.sync_data()?;
        ranges.sort_unstable_by_key(|&(i, _)| i);
        let mut saved = 0;
        let mut cursor = 0;
        while cursor < ranges.len() {
            let (index, mut count) = ranges[cursor];
            cursor += 1;
            while let Some(&(next, n)) = ranges.get(cursor) {
                if next != index + count as u64 || count + n > crate::MAX_GROUP {
                    break;
                }
                count += n;
                cursor += 1;
            }
            let start = version.range(index).0;
            let end = version.range(index + count as u64 - 1).1;
            self.bitmap.seek(SeekFrom::Start(index))?;
            self.bitmap.write_all(&[1; crate::MAX_GROUP][..count])?;
            saved += end - start;
        }
        self.bitmap.sync_data()?;
        self.saved += saved;
        Ok(())
    }

    pub fn publish(self, target: &Target, size: u64) -> Result<()> {
        ensure!(
            self.saved == size && self.missing.is_empty(),
            tr("分块未全部写入", "Some blocks are missing")
        );
        self.data.sync_all()?;
        drop(self);
        // 发布失败保留已落盘的数据，不覆盖传输过程中出现的同名文件。
        let mut data = TempPath::try_from_path(target.work.join("data"))?;
        data.disable_cleanup(true);
        data.persist_noclobber(&target.output).context(tr(
            "无法发布文件，已保留断点，请检查目标是否已存在",
            "Cannot save the final file. Progress kept. Check whether the file already exists.",
        ))?;
        // 目标文件已发布。清理失败不应令用户误以为下载失败而重试。
        let _ = fs::remove_file(target.work.join("version.json"));
        let _ = fs::remove_file(target.work.join("done"));
        Ok(())
    }
}
