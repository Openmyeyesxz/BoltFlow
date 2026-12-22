//! GPUI 只读进度快照，传输与写盘由独立的 Tokio 运行时负责。
//! 本地历史保存可重新提交的参数；引擎自己的分块记录才是恢复依据。
use anyhow::{Context, Result, ensure};
use boltflow::local_format;
use boltflow::locale::tr;
use boltflow::{Controls, DownloadOptions, Network, Outcome, Progress};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File},
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering::Relaxed, mpsc},
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{Notify, watch},
};
use url::Url;

use crate::plan::{self, Schedule};

mod completed;
mod maintenance;
use completed::CompletedFile;
use maintenance::{Cleaning, Recovery};
mod estimate;
use estimate::{Estimate, SAMPLE_INTERVAL};
mod task_log;
use task_log::TaskLog;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AfterDownload {
    #[default]
    Nothing,
    OpenFolder,
    Quit,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Behavior {
    pub parallel: usize,
    pub global_kib: u64,
    pub reconnect: bool,
    pub background: bool,
    pub notify: bool,
    pub notify_failure: bool,
    pub after_download: AfterDownload,
    pub floating: bool,
    pub theme: Appearance,
    pub english: bool,
    pub hide_idle: bool,
    pub snap_edges: bool,
    pub resume_on_launch: bool,
    pub clipboard: bool,
}
impl Default for Behavior {
    fn default() -> Self {
        Self {
            parallel: 2,
            global_kib: 0,
            reconnect: true,
            background: true,
            notify: true,
            notify_failure: false,
            after_download: AfterDownload::Nothing,
            floating: false,
            theme: Appearance::System,
            english: false,
            hide_idle: false,
            snap_edges: true,
            resume_on_launch: false,
            clipboard: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Waiting,
    Running,
    Pausing,
    Paused,
    Complete,
    Failed,
    Scheduled,
    Reconnecting,
}
impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Waiting => tr("排队中", "Queued"),
            Self::Running => tr("下载中", "Active"),
            Self::Pausing => tr("正在暂停", "Pausing"),
            Self::Paused => tr("已暂停", "Paused"),
            Self::Complete => tr("已完成", "Done"),
            Self::Failed => tr("失败", "Failed"),
            Self::Scheduled => tr("已定时", "Scheduled"),
            Self::Reconnecting => tr("等待重连", "Reconnecting"),
        }
    }
    pub fn active(self) -> bool {
        matches!(self, Self::Running | Self::Pausing)
    }
    pub fn removable(self) -> bool {
        matches!(self, Self::Paused | Self::Failed | Self::Complete)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileTask {
    pub url: String,
    pub path: PathBuf,
    pub state: State,
    pub connections: usize,
    pub limit: u64,
    pub ramp: bool,
    pub saved: u64,
    pub total: u64,
    // 由当前断点或引擎提供，不在历史文件里维护第二份分片进度。
    #[serde(skip)]
    pub segments: (usize, usize),
    #[serde(skip)]
    pub may_restart: bool,
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<boltflow::Issue>,
    #[serde(default)]
    pub pending_url: Option<String>,
    #[serde(default)]
    pub log: TaskLog,
    #[serde(default)]
    pub schedule: Schedule,
}

impl FileTask {
    // 换链核验期间原地址仍可恢复，候选地址也已经占用，单条和批量导入共用这组链接。
    pub(crate) fn linked_urls(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.url.as_str()).chain(self.pending_url.as_deref())
    }

    /// 只采纳已确认属于本任务的断点。历史可能早于最后一次断点提交。
    fn restore_checkpoint(&mut self) -> Result<()> {
        let info = boltflow::inspect_checkpoint(&self.path)?;
        self.apply_checkpoint(info)
    }

    fn apply_checkpoint(&mut self, info: Option<boltflow::CheckpointInfo>) -> Result<()> {
        self.saved = 0;
        self.segments = (0, 0);
        self.may_restart = false;
        let Some(checkpoint) = info else {
            return Ok(());
        };
        // 新链接已落盘，但桌面端可能还没来得及收到换链成功的事件。
        let matches = |url: &str| url.split('#').next() == Some(checkpoint.source.as_str());
        if self.pending_url.as_deref().is_some_and(matches) {
            self.url = self.pending_url.take().unwrap();
            self.record(tr("已更新下载链接", "URL updated"));
        } else {
            ensure!(matches(&self.url), boltflow::Issue::Version);
        }
        self.saved = checkpoint.saved;
        self.total = checkpoint.total;
        self.segments = checkpoint.media.unwrap_or_default();
        self.may_restart = checkpoint.may_restart;
        Ok(())
    }

    fn clear_error(&mut self) {
        self.error.clear();
        self.issue = None;
    }

    fn record(&mut self, event: impl std::fmt::Display) {
        let now: chrono::DateTime<chrono::Utc> = std::time::SystemTime::now().into();
        self.log
            .push_back(format!("{}    {event}", now.format("%Y-%m-%d %H:%M:%S")));
        if self.state == State::Complete {
            self.log.compact();
        }
    }
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Preferences {
    pub folders: bool,
    pub network: Network,
    #[serde(default)]
    pub windows: crate::placement::WindowPositions,
    #[serde(default)]
    pub behavior: Behavior,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Defaults {
    pub connections: usize,
    pub limit: u64,
    pub ramp: bool,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            connections: boltflow::DEFAULT_CONNECTIONS,
            limit: 0,
            ramp: false,
        }
    }
}

// 配置小且变更频繁，单独原子保存，移动窗口、调速或切换外观都不必重写任务列表。
#[derive(Serialize, Deserialize)]
struct Settings {
    folder: PathBuf,
    defaults: Defaults,
    preferences: Preferences,
}

#[derive(Serialize, Deserialize)]
pub struct History<T = Vec<FileTask>> {
    pub folder: PathBuf,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub preferences: Preferences,
    pub tasks: T,
    // 撤销期内异常退出，下次打开仍能收尾。只保存待清理的任务路径和来源。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cleanup: Vec<Cleanup>,
    #[serde(default, skip_serializing_if = "is_zero")]
    cleanup_errors: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum Cleanup {
    Partial {
        path: PathBuf,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_url: Option<String>,
    },
    Local {
        path: PathBuf,
        completed: CompletedFile,
    },
}

impl RemovedRecords {
    fn cleanup(&self) -> Vec<Cleanup> {
        self.entries
            .iter()
            .filter(|(_, row)| row.file.state != State::Complete)
            .map(|(_, row)| Cleanup::Partial {
                path: row.file.path.clone(),
                url: row.file.url.clone(),
                pending_url: row.file.pending_url.clone(),
            })
            .chain(self.local.iter().cloned())
            .collect()
    }
}

pub fn location() -> Result<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = std::env::current_exe()?
        .parent()
        .context(tr("无法定位应用目录", "Cannot locate the app folder"))?
        .to_path_buf();
    #[cfg(target_os = "windows")]
    let (folder, previous) = ("boltflow-data", "luodian-data");
    #[cfg(not(target_os = "windows"))]
    let base =
        dirs::data_local_dir().context(tr("无法定位数据目录", "Cannot locate the data folder"))?;
    #[cfg(not(target_os = "windows"))]
    let (folder, previous) = ("BoltFlow", "Luodian");
    let current = base.join(folder).join("tasks.json");
    let legacy = base.join(previous).join("tasks.json");
    if !current.try_exists()?
        && !current.with_extension("json.bak").is_file()
        && !current.with_extension("json.pending").is_file()
        && (legacy.is_file()
            || legacy.with_extension("json.bak").is_file()
            || legacy.with_extension("json.pending").is_file())
    {
        return Ok(legacy);
    }
    Ok(current)
}

// 大量历史记录使用较大的流式缓冲区，避免每次保存额外构造整份 JSON。
const HISTORY_BUFFER: usize = 64 * 1024;
pub(crate) const EXIT_BUDGET: Duration = Duration::from_secs(3);
// 下载收尾和文件清理共用截止时间，最后留出时间原子替换历史。
const EXIT_SAVE_MARGIN: Duration = Duration::from_millis(500);

struct HistoryRetry {
    at: Option<Instant>,
    attempt: usize,
    notice: String,
}

mod persistence;
use persistence::write_json;
struct Run {
    control: watch::Sender<Controls>,
    stats: Arc<Progress>,
    finish: mpsc::Receiver<Result<Outcome>>,
    sample: Option<(Instant, u64)>,
    eta: Estimate,
    rates: VecDeque<f64>,
    // 等待引擎确认暂停，旧任务退出并释放文件后才允许再次入队。
    resume_after_pause: bool,
}

pub struct Row {
    pub id: usize,
    pub file: FileTask,
    pub received: u64,
    pub active: usize,
    pub speed: f64,
    pub resumable: Option<bool>,
    pub checking: bool,
    pub checked_bytes: u64,
    pub retries: usize,
    pub parts: boltflow::Snapshot,
    reconnect_at: Option<Instant>,
    backoff: u64,
    // 传输通道和最近一分钟的速度只属于活动任务，结束时立即释放。
    running: Option<Box<Run>>,
}

// 写入时直接遍历借用的行，只保存 FileTask。运行时句柄、速度曲线和分块快照留在内存。
impl Serialize for Row {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.file.serialize(serializer)
    }
}

impl Row {
    pub const VISIBLE_RATES: usize = 60;

    pub fn rates(&self) -> &VecDeque<f64> {
        static EMPTY: VecDeque<f64> = VecDeque::new();
        self.running.as_ref().map_or(&EMPTY, |run| &run.rates)
    }

    /// 使用采样发生时的时间，避免重绘或切换页面时重新播放动画。
    pub fn last_sample_time(&self) -> Option<Instant> {
        self.running.as_ref()?.sample.map(|(when, _)| when)
    }

    pub fn eta_seconds(&self) -> Option<u64> {
        if self.file.state != State::Running || self.checking || self.received >= self.file.total {
            return None;
        }
        self.running.as_ref()?.eta.seconds
    }

    pub fn reconnect_seconds(&self) -> Option<u64> {
        if self.file.state != State::Reconnecting {
            return None;
        }
        let remaining = self.reconnect_at?.saturating_duration_since(Instant::now());
        Some(remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0))
    }

    pub fn fraction(&self) -> f32 {
        if self.file.state == State::Complete {
            1.
        } else if self.file.segments.1 > 0 {
            self.file.segments.0 as f32 / self.file.segments.1 as f32
        } else if self.file.total > 0 {
            self.received as f32 / self.file.total as f32
        } else {
            0.
        }
    }

    pub fn ready_to_save(&self) -> bool {
        self.file.state == State::Paused
            && self.resumable == Some(true)
            && self.file.total > 0
            && self.file.saved == self.file.total
            && self.file.pending_url.is_none()
    }

    fn idle(id: usize, mut file: FileTask) -> Self {
        // 即使上次异常关闭，也等用户确认继续，不在打开窗口时占用网络。
        if file.state.active() || matches!(file.state, State::Waiting | State::Reconnecting) {
            file.state = State::Paused;
        }
        let resumable = (file.state != State::Complete && file.saved > 0).then_some(true);
        Self {
            id,
            received: file.saved,
            file,
            speed: 0.,
            resumable,
            checking: false,
            checked_bytes: 0,
            retries: 0,
            parts: Default::default(),
            reconnect_at: None,
            backoff: 5,
            active: 0,
            running: None,
        }
    }

    // 先准备将要持久化的任务状态，不创建下载线程或工作文件。
    fn prepare_start(&mut self) -> Result<(Url, Controls)> {
        let url = Url::parse(self.file.pending_url.as_ref().unwrap_or(&self.file.url))?;
        let settings = Controls::new(self.file.connections, self.file.limit)?;
        self.file.record(if self.file.pending_url.is_some() {
            tr("请求更新下载链接", "Requested a new URL")
        } else {
            tr("开始传输", "Transfer started")
        });
        self.file.state = State::Running;
        self.file.schedule.start = None;
        self.file.clear_error();
        Ok((url, settings))
    }

    fn start(
        &mut self,
        url: Url,
        settings: Controls,
        handle: &Handle,
        network: &Network,
        bandwidth: Arc<boltflow::Bandwidth>,
        wake: Arc<Notify>,
    ) {
        let (control, rx) = watch::channel(settings);
        let stats = Arc::new(Progress::default());
        let progress = stats.clone();
        // 每次传输只发送一次终态。运行中非阻塞读取，退出时可以限时接收。
        let (tx, finish) = mpsc::sync_channel(1);
        let path = self.file.path.clone();
        let options = DownloadOptions {
            ramp: self.file.ramp,
            network: network.clone(),
            renew: self.file.pending_url.is_some(),
            bandwidth: Some(bandwidth),
        };
        handle.spawn(async move {
            let result = boltflow::download_with(url, &path, options, rx, progress).await;
            let _ = tx.send(result);
            wake.notify_one();
        });
        self.running = Some(Box::new(Run {
            control,
            stats,
            finish,
            sample: None,
            eta: Estimate::default(),
            rates: VecDeque::new(),
            resume_after_pause: false,
        }));
        self.reconnect_at = None;
        self.resumable = None;
        self.checking = false;
        self.retries = 0;
    }

    // 暂停前读取引擎的最新状态。首页上一次绘制可能还没有显示刚到达的数据。
    pub fn pause_loses_progress(&self) -> bool {
        self.file.state == State::Running
            && self.running.as_ref().is_some_and(|run| {
                let s = &run.stats;
                s.active.load(Relaxed) > 0
                    && s.media_segments.load(Relaxed) == 0
                    && !s.checking.load(Relaxed)
                    && s.received.load(Relaxed) > 0
                    && (s.may_restart.load(Relaxed) || !s.resumable.load(Relaxed))
            })
    }

    fn fail(&mut self, err: anyhow::Error) {
        self.file.state = State::Failed;
        self.file.pending_url = None;
        self.file.issue = boltflow::Issue::from_error(&err);
        self.file.error = format!("{err:#}");
        self.file
            .record(local_format!("失败 · {}", "Failed · {}", self.file.error));
    }

    fn transfer_failed(&mut self, error: anyhow::Error, reconnect: bool) {
        if reconnect
            && self.file.state != State::Pausing
            && boltflow::is_network_interruption(&error)
        {
            // 临时中断时保留正在核验的候选地址，下次启动仍由用户的恢复偏好决定。
            self.file.state = State::Reconnecting;
            self.reconnect_at = Some(Instant::now() + Duration::from_secs(self.backoff));
            self.file.record(local_format!(
                "网络中断，{} 秒后重新连接",
                "Connection lost. Retrying in {} s",
                self.backoff
            ));
            self.backoff = (self.backoff * 2).min(60);
        } else {
            self.fail(error);
        }
    }

    pub fn pause(&mut self) {
        if let Some(run) = &mut self.running {
            run.resume_after_pause = false;
            run.control.send_modify(|s| s.paused = true);
            self.file.state = State::Pausing;
        } else if matches!(
            self.file.state,
            State::Waiting | State::Scheduled | State::Reconnecting
        ) {
            self.file.state = State::Paused;
            self.reconnect_at = None;
            self.file.record(tr("已暂停等待", "Paused while waiting"));
        }
    }

    pub fn resume(&mut self) {
        match self.file.state {
            State::Pausing => {
                if let Some(run) = &mut self.running {
                    run.resume_after_pause = true;
                }
            }
            State::Paused | State::Failed | State::Reconnecting => {
                self.reconnect_at = None;
                let now = plan::now();
                // 若此时已经到点，交给 tick 统一消费暂停计划，不能先发起请求。
                if self.file.schedule.stop.is_some_and(|at| at <= now) {
                    return;
                }
                self.file.clear_error();
                // 暂停期间保留原计划；尚未到时的任务回到定时队列。
                if self.file.schedule.start.is_some_and(|at| at > now) {
                    self.file.state = State::Scheduled;
                } else {
                    self.file.schedule.start = None;
                    self.file.state = State::Waiting;
                }
            }
            _ => {}
        }
    }

    fn set_schedule(&mut self, plan: Schedule) {
        self.file.schedule = plan;
        if plan.start.is_some() {
            self.file.state = State::Scheduled;
            self.file.clear_error();
        } else if self.file.state == State::Scheduled {
            self.file.state = State::Waiting;
        }
        self.file.record(tr("更新定时计划", "Schedule updated"));
    }

    fn complete(&mut self, size: u64) {
        self.file.state = State::Complete;
        self.file.pending_url = None;
        self.file.saved = size;
        self.file.total = size;
        self.file.schedule = Schedule::default();
        self.file.record(local_format!(
            "完成 · {size} 字节",
            "Completed · {size} bytes"
        ));
    }

    // 返回 true 表示发生状态转换，需要写回历史并调度下一项。
    fn poll(&mut self, reconnect: bool) -> bool {
        let Some(run) = &mut self.running else {
            return false;
        };
        let result = run.finish.try_recv();
        let stats = &run.stats;
        if stats.resumable.load(Relaxed) || stats.media_segments.load(Relaxed) > 0 {
            stats.blocks.snapshot_into(&mut self.parts);
        }
        self.checking = stats.checking.load(Relaxed);
        self.checked_bytes = stats.checked_bytes.load(Relaxed);
        let segments = stats.media_segments.load(Relaxed);
        if segments > 0 {
            self.file.segments = (stats.media_done.load(Relaxed), segments);
        }
        self.file.may_restart = stats.may_restart.load(Relaxed);
        let retries = stats.retries.load(Relaxed);
        if retries > self.retries {
            // 重试会撤回尚未提交的在途字节，即使本次采样已经重新超过原进度。
            run.eta = Estimate::default();
            self.retries = retries;
            let slow = stats.slow_replacements.load(Relaxed);
            let busy = stats.congestion_events.load(Relaxed);
            let mut note = local_format!(
                "本次传输已自动重试 {retries} 次",
                "Automatic retries · {retries}"
            );
            if slow != 0 {
                note.push_str(&local_format!(
                    " · 替换慢请求 {slow} 次",
                    " · Slow requests replaced {slow}"
                ));
            }
            if busy != 0 {
                note.push_str(&local_format!(
                    " · 服务端繁忙退让 {busy} 次",
                    " · Server backoffs {busy}"
                ));
            }
            self.file.record(note);
        }
        // 新链接核验成功后再替换历史链接。核验失败或暂停时保留原链接。
        let accepted = stats.accepted.load(std::sync::atomic::Ordering::Acquire);
        let switched = accepted && self.file.pending_url.is_some();
        if switched {
            self.file.url = self.file.pending_url.take().unwrap();
            self.file.record(tr("已更新下载链接", "URL updated"));
        }
        self.active = stats.active.load(Relaxed);
        if self.active > 0 || stats.resumable.load(Relaxed) {
            self.resumable = Some(stats.resumable.load(Relaxed));
            self.file.total = stats.total.load(Relaxed);
            let committed = stats.saved.load(Relaxed);
            if committed > self.file.saved {
                self.backoff = 5;
            }
            self.file.saved = committed;
            let previous = self.received;
            self.received = stats.received.load(Relaxed);
            let now = Instant::now();
            if self.checking || self.active == 0 || self.received < previous {
                run.eta = Estimate::default();
            } else {
                run.eta.observe(now, self.received, self.file.total);
            }
            if let Some((last, rx)) = run.sample {
                if now.duration_since(last) >= SAMPLE_INTERVAL {
                    self.speed = self.received.saturating_sub(rx) as f64
                        / now.duration_since(last).as_secs_f64();
                    // 额外保留一个离开左边界的样本，供 60 秒窗口平移时插值。
                    if run.rates.len() == Row::VISIBLE_RATES + 1 {
                        run.rates.pop_front();
                    }
                    run.rates.push_back(self.speed);
                    run.sample = Some((now, self.received));
                }
            } else {
                run.sample = Some((now, self.received));
            }
        }
        let outcome = match result {
            Err(mpsc::TryRecvError::Empty) => return switched,
            Err(_) => Err(anyhow::anyhow!(tr(
                "下载线程意外退出",
                "The download worker stopped unexpectedly"
            ))),
            Ok(v) => v,
        };
        // 只在传输结束时汇总，不为每次探测写一条历史。
        if let Some(s) = stats.connection_stats.get()
            && s.changes > 0
        {
            self.file.record(local_format!(
                "智能调节 · 并发目标 {}–{} 路 · 调整 {} 次",
                "Adaptive · Target {}–{} connections · {} changes",
                s.min,
                s.max,
                s.changes
            ));
        }
        let resume_after_pause = run.resume_after_pause;
        self.running = None;
        self.checking = false;
        self.active = 0;
        self.speed = 0.;
        match outcome {
            Ok(Outcome::Complete(size)) => self.complete(size),
            Ok(Outcome::Paused { saved, resumable }) => {
                self.file.state = State::Paused;
                if resumable {
                    self.file.saved = saved;
                }
                self.file.record(local_format!(
                    "暂停 · 已保存 {} 字节",
                    "Paused · {} bytes saved",
                    self.file.saved
                ));
                if resume_after_pause {
                    self.resume();
                }
            }
            Err(e) => self.transfer_failed(e, reconnect),
        }
        if self.file.state != State::Complete {
            for cell in &mut self.parts.cells {
                if matches!(cell, boltflow::Block::Active | boltflow::Block::Retrying) {
                    *cell = boltflow::Block::Pending
                }
            }
        }
        self.received = self.file.saved;
        true
    }
}

/// 只交付本轮进入终态的文件名。历史记录和改动设置本身不会触发操作。
#[derive(Default)]
pub struct Completions {
    pub names: Vec<String>,
    pub failed: Vec<String>,
    pub folders: Vec<PathBuf>,
    pub quit: bool,
}

// 只在内存中保留最近一批可撤销记录的完整内容及原位置。
struct RemovedRecords {
    entries: Vec<(usize, Row)>,
    next_id: usize,
    local: Vec<Cleanup>,
}

pub(crate) struct CheckedRemoval {
    ids: HashSet<usize>,
    completed: HashSet<usize>,
    local: Vec<Cleanup>,
}

fn capture_files(files: Vec<(PathBuf, u64)>) -> Result<Vec<Cleanup>> {
    let mut local = Vec::with_capacity(files.len());
    for (path, size) in files {
        let Some(completed) = CompletedFile::capture(&path).context(tr(
            "无法核对本地文件，请取消勾选后重试",
            "Cannot check the file. Uncheck file deletion to continue.",
        ))?
        else {
            continue;
        };
        ensure!(
            completed.matches_length(size),
            tr(
                "文件大小已变，请取消勾选后重试",
                "The file size changed. Uncheck file deletion to continue."
            )
        );
        local.push(Cleanup::Local { path, completed });
    }
    Ok(local)
}

// 一次调度只暂存本轮被选中的任务，写入失败时不改动其他任务的运行状态。
struct PlannedStart {
    index: usize,
    before: FileTask,
    request: Option<(Url, Controls)>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub struct TransferSummary {
    pub active: usize,
    pub speed: u64,
    pub next_retry: Option<u64>,
}

impl TransferSummary {
    pub fn busy(&self) -> bool {
        self.active > 0 || self.next_retry.is_some()
    }
}

pub struct Queue {
    recovery: Option<Recovery>,
    startup_cleanup: Vec<Cleanup>,
    cleaning: Vec<Cleaning>,
    cleanup_errors: usize,
    shutting_down: bool,
    pub(crate) exit_signal: Option<mpsc::Sender<String>>,
    pub rows: Vec<Row>,
    pub wake: Arc<Notify>,
    needs_save: bool,
    history_retry: Option<HistoryRetry>,
    settings_dirty: bool,
    poll_revision: Option<(u64, usize)>,
    poll_rows: Vec<usize>,
    // 列表缓存只依赖任务增删、顺序和状态，传输进度及窗口位置不需要重新筛选。
    pub list_revision: u64,
    pub folder: PathBuf,
    pub defaults: Defaults,
    pub preferences: Preferences,
    pub notice: Option<String>,
    start_failures: Vec<String>,
    opened_folders: HashSet<PathBuf>,
    bandwidth: Arc<boltflow::Bandwidth>,
    file: PathBuf,
    next_id: usize,
    removed: Option<RemovedRecords>,
    pub(crate) runtime: Handle,
}

impl Queue {
    // 启动只读历史，不在首窗前访问下载目标目录。
    pub fn load(file: PathBuf, runtime: Handle) -> Result<Self> {
        let (history, notice) = History::restore(&file)
            .context(tr("读取任务历史失败", "Could not load download history"))?;
        let bandwidth = Arc::new(boltflow::Bandwidth::default());
        bandwidth.set_kib(history.preferences.behavior.global_kib)?;
        let restore = history.preferences.behavior.resume_on_launch;
        let now = plan::now();
        let mut needs_save = false;
        let rows: Vec<Row> = history
            .tasks
            .into_iter()
            .enumerate()
            .map(|(id, f)| {
                let interrupted =
                    f.state.active() || matches!(f.state, State::Waiting | State::Reconnecting);
                needs_save |= interrupted;
                let resume = restore
                    && matches!(
                        f.state,
                        State::Running | State::Waiting | State::Reconnecting
                    )
                    && f.schedule.stop.is_none_or(|at| at > now);
                let check = f.state != State::Complete
                    && (f.state.active()
                        || matches!(f.state, State::Reconnecting | State::Paused | State::Failed)
                        || f.saved > 0
                        || f.pending_url.is_some());
                let mut row = Row::idle(id, f);
                if resume {
                    row.file.state = State::Waiting;
                }
                row.checking = check;
                row
            })
            .collect();
        let queue = Self {
            next_id: rows.len(),
            list_revision: 0,
            wake: Arc::new(Notify::new()),
            needs_save,
            history_retry: None,
            settings_dirty: false,
            poll_revision: None,
            poll_rows: Vec::new(),
            removed: None,
            rows,
            folder: history.folder,
            defaults: history.defaults,
            preferences: history.preferences,
            file,
            runtime,
            notice,
            start_failures: Vec::new(),
            opened_folders: HashSet::new(),
            bandwidth,
            recovery: None,
            cleaning: Vec::new(),
            cleanup_errors: history.cleanup_errors,
            startup_cleanup: history.cleanup,
            shutting_down: false,
            exit_signal: None,
        };
        Ok(queue)
    }

    pub fn find(&self, id: usize) -> Option<&Row> {
        self.rows.iter().find(|r| r.id == id)
    }
    pub fn change(&mut self, id: usize) -> Option<&mut Row> {
        self.rows.iter_mut().find(|r| r.id == id)
    }

    fn detach_records(&mut self, ids: &HashSet<usize>) -> RemovedRecords {
        let mut entries = Vec::with_capacity(ids.len());
        let mut kept = Vec::with_capacity(self.rows.len() - ids.len());
        for (index, row) in self.rows.drain(..).enumerate() {
            if ids.contains(&row.id) {
                entries.push((index, row));
            } else {
                kept.push(row);
            }
        }
        self.rows = kept;
        RemovedRecords {
            entries,
            next_id: self.next_id,
            local: Vec::new(),
        }
    }

    fn restore_records(&mut self, batch: RemovedRecords) {
        // 新任务插入队首。按原下标一次合并，避免清空大批记录后逐行插入。
        let added = self.next_id - batch.next_id;
        let mut rows = Vec::with_capacity(self.rows.len() + batch.entries.len());
        let mut kept = self.rows.drain(..);
        for (index, row) in batch.entries {
            let before = added + index - rows.len();
            rows.extend(kept.by_ref().take(before));
            rows.push(row);
        }
        rows.extend(kept);
        self.rows = rows;
    }

    pub fn remove_records(&mut self, ids: impl IntoIterator<Item = usize>) -> Result<usize> {
        self.remove_selected(ids, &HashSet::new())
    }

    /// delete_files 只包含用户在本次确认时明确同意删除的已完成任务 ID。
    pub fn remove_selected(
        &mut self,
        ids: impl IntoIterator<Item = usize>,
        delete_files: &HashSet<usize>,
    ) -> Result<usize> {
        let local = capture_files(self.file_candidates(delete_files))?;
        self.commit_removal(CheckedRemoval {
            ids: ids.into_iter().collect(),
            completed: delete_files.clone(),
            local,
        })
    }

    fn file_candidates(&self, ids: &HashSet<usize>) -> Vec<(PathBuf, u64)> {
        if ids.is_empty() {
            return Vec::new();
        }
        self.rows
            .iter()
            .filter(|row| ids.contains(&row.id) && row.file.state == State::Complete)
            .map(|row| (row.file.path.clone(), row.file.total))
            .collect()
    }

    pub fn check_batch(
        &self,
        ids: HashSet<usize>,
        completed: HashSet<usize>,
    ) -> tokio::task::JoinHandle<Result<CheckedRemoval>> {
        let files = self.file_candidates(&completed);
        self.runtime.spawn_blocking(move || {
            Ok(CheckedRemoval {
                ids,
                completed,
                local: capture_files(files)?,
            })
        })
    }

    pub fn commit_removal(&mut self, checked: CheckedRemoval) -> Result<usize> {
        let CheckedRemoval {
            ids,
            completed: delete_files,
            local,
        } = checked;
        // 从打开确认到提交，任务可能已通过托盘重新启动。整批校验后再移除。
        let eligible = self
            .rows
            .iter()
            .filter(|row| {
                ids.contains(&row.id) && row.file.state.removable() && row.running.is_none()
            })
            .count();
        ensure!(
            eligible > 0 && eligible == ids.len(),
            tr(
                "任务状态已变，请重新选择",
                "Tasks changed. Check your selection and try again."
            )
        );
        if !delete_files.is_empty() {
            let approved: HashSet<_> = self
                .rows
                .iter()
                .filter(|r| ids.contains(&r.id) && r.file.state == State::Complete)
                .map(|r| r.id)
                .collect();
            ensure!(
                approved == delete_files,
                tr(
                    "已完成任务发生变化，请重新确认",
                    "Completed downloads changed. Confirm again.",
                )
            );
        }
        let mut removed = self.detach_records(&ids);
        removed.local = local;
        let prior = self.removed.replace(removed);
        let earlier = prior
            .as_ref()
            .map(RemovedRecords::cleanup)
            .unwrap_or_default();
        if let Err(err) = self.write_with_cleanup(earlier.clone()) {
            let removed = self.removed.take().unwrap();
            self.removed = prior;
            self.restore_records(removed);
            return Err(err.context(tr(
                "保存失败，记录已保留",
                "Could not save history. Entries kept.",
            )));
        }
        self.finish_cleanup(earlier);
        self.list_changed();
        Ok(eligible)
    }

    pub fn can_undo_remove(&self) -> bool {
        self.removed.is_some()
    }

    pub fn pending_local_files(&self) -> usize {
        self.removed.as_ref().map_or(0, |batch| batch.local.len())
    }

    pub fn clear_undo(&mut self) {
        if let Some(batch) = self.removed.take() {
            self.finish_cleanup(batch.cleanup());
        }
    }
    pub fn undo_remove(&mut self) -> Result<usize> {
        let batch = self
            .removed
            .as_ref()
            .context(tr("没有可恢复的记录", "No entries to restore"))?;
        if self.next_id != batch.next_id {
            let new_paths: HashSet<_> = self
                .rows
                .iter()
                .filter(|r| r.id >= batch.next_id)
                .map(|r| r.file.path.to_string_lossy().to_lowercase())
                .collect();
            ensure!(
                !batch.entries.iter().any(|(_,r)| new_paths.contains(&r.file.path.to_string_lossy().to_lowercase())),
                tr("新任务正在使用同一保存路径，无法恢复记录", "A new task uses this path. Entries were not restored.")
            );
        }
        let ids: HashSet<_> = batch.entries.iter().map(|(_, r)| r.id).collect();
        let mut batch = self.removed.take().unwrap();
        let local = std::mem::take(&mut batch.local);
        self.restore_records(batch);
        if let Err(err) = self.write() {
            let mut batch = self.detach_records(&ids);
            batch.local = local;
            self.removed = Some(batch);
            return Err(err.context(tr(
                "保存失败，无法恢复记录",
                "Could not save history. Entries were not restored.",
            )));
        }
        self.list_changed();
        Ok(ids.len())
    }

    fn write(&mut self) -> Result<()> {
        self.write_with_cleanup(Vec::new())
    }

    fn write_with_cleanup(&mut self, mut cleanup: Vec<Cleanup>) -> Result<()> {
        cleanup.extend(self.pending_cleanups());
        let history = History {
            folder: self.folder.clone(),
            defaults: self.defaults,
            preferences: self.preferences.clone(),
            tasks: self.rows.as_slice(),
            cleanup,
            cleanup_errors: self.cleanup_errors,
        };
        write_json(&self.file, &history)?;
        self.needs_save = false;
        if let Some(retry) = self.history_retry.take()
            && self.notice.as_ref() == Some(&retry.notice)
        {
            self.notice = None;
        }
        Ok(())
    }
    // 默认值独立于每个任务的设置。写入失败时保留原配置，用户可在表单内重试。
    pub fn set_defaults(
        &mut self,
        folder: PathBuf,
        defaults: Defaults,
        preferences: Preferences,
    ) -> Result<()> {
        if folder == self.folder
            && defaults == self.defaults
            && preferences.behavior == self.preferences.behavior
            && preferences.folders == self.preferences.folders
            && preferences.network.proxy == self.preferences.network.proxy
            && preferences.network.user_agent == self.preferences.network.user_agent
        {
            return Ok(());
        }
        Controls::new(defaults.connections, defaults.limit)?;
        preferences.network.validate()?;
        ensure!(
            (1..=8).contains(&preferences.behavior.parallel),
            tr(
                "队列并发数应为 1 至 8",
                "Choose 1 to 8 concurrent downloads"
            )
        );
        ensure!(
            preferences.behavior.global_kib.checked_mul(1024).is_some(),
            tr("全局限速数值过大", "The total speed limit is too high")
        );
        let settings = Settings {
            folder,
            defaults,
            preferences,
        };
        write_json(&self.file.with_file_name("settings.json"), &settings).context(tr(
            "无法保存默认下载设置",
            "Could not save download settings",
        ))?;
        let old = self.preferences.behavior;
        self.folder = settings.folder;
        self.defaults = settings.defaults;
        self.preferences = settings.preferences;
        self.settings_dirty = false;
        self.bandwidth
            .set_kib(self.preferences.behavior.global_kib)?;
        if self.preferences.behavior.global_kib != old.global_kib {
            for row in &mut self.rows {
                if let Some(run) = &mut row.running {
                    run.eta = Estimate::default();
                }
            }
        }
        let mut reschedule = self.preferences.behavior.parallel > old.parallel
            && self.rows.iter().any(|r| r.file.state == State::Waiting);
        if !self.preferences.behavior.reconnect {
            for row in &mut self.rows {
                if row.file.state == State::Reconnecting {
                    row.pause();
                    reschedule = true;
                }
            }
        }
        if reschedule {
            self.schedule();
        }
        Ok(())
    }
    pub fn position_changed(&mut self) {
        self.settings_dirty = true;
    }

    pub(crate) fn save_pending_settings(&mut self) -> bool {
        if !self.settings_dirty {
            return true;
        }
        let settings = Settings {
            folder: self.folder.clone(),
            defaults: self.defaults,
            preferences: self.preferences.clone(),
        };
        if let Err(err) = write_json(&self.file.with_file_name("settings.json"), &settings) {
            self.notice = Some(local_format!(
                "无法保存下载设置：{err}",
                "Could not save download settings · {err}"
            ));
            return false;
        }
        self.settings_dirty = false;
        true
    }

    pub fn set_floating(&mut self, show: bool) -> bool {
        let mut preferences = self.preferences.clone();
        preferences.behavior.floating = show;
        if let Err(error) = self.set_defaults(self.folder.clone(), self.defaults, preferences) {
            self.notice = Some(error.to_string());
            return false;
        }
        true
    }

    pub fn save(&mut self) -> bool {
        self.save_with_retry(0)
    }

    // 仅重试已生效的状态变更。提交失败并已回滚的表单、移除和设置不能自动重放。
    fn save_with_retry(&mut self, attempt: usize) -> bool {
        const DELAYS_SECS: [u64; 6] = [2, 4, 8, 16, 32, 60];
        if let Err(err) = self.write() {
            self.needs_save = true;
            let notice = local_format!("任务历史保存失败：{err}", "Could not save history · {err}");
            if attempt == 0
                || self
                    .history_retry
                    .as_ref()
                    .is_some_and(|previous| self.notice.as_ref() == Some(&previous.notice))
            {
                self.notice = Some(notice.clone());
            }
            self.history_retry = Some(HistoryRetry {
                at: DELAYS_SECS
                    .get(attempt)
                    .map(|&seconds| Instant::now() + Duration::from_secs(seconds)),
                attempt: attempt + 1,
                notice,
            });
            if attempt == 0 {
                self.wake.notify_one();
            }
            return false;
        }
        true
    }
    /// 无法使用此位置的断点时返回 None，交由新建表单提示另存，避免先发出网络请求。
    pub fn add(&mut self, mut task: FileTask) -> Result<Option<usize>> {
        ensure!(
            !self.cleaning_paths().any(|p| p
                .to_string_lossy()
                .eq_ignore_ascii_case(&task.path.to_string_lossy())),
            tr(
                "文件正在清理，请稍后重试",
                "File cleanup in progress. Try again shortly."
            )
        );
        ensure!(
            !self
                .rows
                .iter()
                .any(|r| r.file.path == task.path && r.file.state != State::Complete),
            tr(
                "队列已有同名任务，请更改文件名或继续原任务",
                "This name is in use. Rename the file or resume the existing download."
            )
        );
        ensure!(
            !task.path.try_exists()?,
            tr(
                "文件已存在，请更换文件名",
                "A file with this name already exists. Choose another name."
            )
        );
        if task.restore_checkpoint().is_err() {
            return Ok(None);
        }
        // 撤销期内保留的分块仍属于原任务，不能当作孤立断点自动接管。
        if task.saved > 0
            && self.removed.as_ref().is_some_and(|batch| {
                batch.entries.iter().any(|(_, row)| {
                    row.file.state != State::Complete
                        && row
                            .file
                            .path
                            .to_string_lossy()
                            .eq_ignore_ascii_case(&task.path.to_string_lossy())
                })
            })
        {
            anyhow::bail!(tr(
                "同名任务正在移除。可撤销移除，或稍后重新添加。",
                "Removal is pending. Undo it or add this download again shortly."
            ));
        }
        self.enqueue(std::iter::once(task)).map(Some)
    }

    fn insert_many(
        &mut self,
        tasks: impl ExactSizeIterator<Item = FileTask> + DoubleEndedIterator,
    ) -> usize {
        let first = self.next_id;
        self.next_id += tasks.len();
        // 编号沿用输入顺序，整批反向放到队首。旧记录只搬移一次，队尾仍最先派发。
        let added = tasks.enumerate().rev().map(|(index, task)| {
            let mut row = Row::idle(first + index, task);
            row.file.record(tr("已加入队列", "Added to queue"));
            row.file.state = if row.file.schedule.start.is_some() {
                State::Scheduled
            } else {
                State::Waiting
            };
            row
        });
        self.rows.splice(..0, added);
        first
    }

    fn enqueue(
        &mut self,
        tasks: impl ExactSizeIterator<Item = FileTask> + DoubleEndedIterator,
    ) -> Result<usize> {
        let first = self.insert_many(tasks);
        if let Err(error) = self.commit_submission() {
            self.rows.drain(..self.next_id - first);
            self.next_id = first;
            return Err(error);
        }
        Ok(first)
    }

    /// 整批检查通过后再入队，重复链接只保留一次。重名依次生成独立目标。
    pub fn batch(&mut self, mut tasks: Vec<FileTask>) -> Result<(usize, usize)> {
        let input = tasks.len();
        // 借用原链接去重，先标记再压缩，避免复制长签名网址。文件名检查前释放集合。
        let mut keep = {
            let mut urls: HashSet<_> = self
                .rows
                .iter()
                .filter(|row| row.file.state != State::Complete)
                .flat_map(|row| row.file.linked_urls())
                .collect();
            tasks
                .iter()
                .map(|file| urls.insert(file.url.as_str()))
                .collect::<Vec<_>>()
                .into_iter()
        };
        tasks.retain(|_| keep.next().unwrap());
        ensure!(
            !tasks.is_empty(),
            tr(
                "没有新链接，任务可能已在队列中",
                "No new links. These downloads may already be queued."
            )
        );
        // 共用已占用的文件名索引记录下个副本序号，避免同一批内从 (1) 反复检查。
        let mut names: std::collections::HashMap<_, u32> = self
            .rows
            .iter()
            .map(|row| (row.file.path.to_string_lossy().to_lowercase(), 1))
            .collect();
        for path in self.cleaning_paths() {
            names.insert(path.to_string_lossy().to_lowercase(), 1);
        }
        if let Some(batch) = &self.removed {
            for (_, row) in &batch.entries {
                if row.file.state != State::Complete {
                    names.insert(row.file.path.to_string_lossy().to_lowercase(), 1);
                }
            }
        }
        for file in &mut tasks {
            let key = file.path.to_string_lossy().to_lowercase();
            let next = names.get(&key).copied();
            // 批量导入同一来源也应复用原进度。不同来源或无法核对的断点仍自动让名。
            if next.is_none() && !file.path.try_exists()? && file.restore_checkpoint().is_ok() {
                names.insert(key, 1);
                continue;
            }
            let (path, next) = crate::files::copy_path_from(&file.path, next.unwrap_or(1), |p| {
                names.contains_key(&p.to_string_lossy().to_lowercase())
            })?;
            names.insert(key, next);
            names.insert(path.to_string_lossy().to_lowercase(), 1);
            file.path = path;
        }
        drop(names);
        let count = tasks.len();
        self.enqueue(tasks.into_iter())?;
        Ok((count, input - count))
    }
    /// 与调度器使用同一顺序：数组末端的等待任务最先派发。
    /// 拖放占用目标位置，None 表示置顶。仅交换等待任务，已开始和定时任务位置不变。
    pub fn reorder_waiting(&mut self, id: usize, target: Option<usize>) -> bool {
        let waiting: Vec<_> = self
            .rows
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, row)| row.file.state == State::Waiting)
            .map(|(index, row)| (index, row.id))
            .collect();
        let rank = |id| waiting.iter().position(|&(_, item)| item == id);
        let Some(from) = rank(id) else {
            return false;
        };
        let to = match target {
            Some(other) => {
                let Some(to) = rank(other) else {
                    return false;
                };
                to
            }
            None => 0,
        };
        if from == to {
            return false;
        }
        let move_item = |rows: &mut [Row], mut source: usize, dest: usize| {
            while source != dest {
                let next = if source < dest {
                    source + 1
                } else {
                    source - 1
                };
                rows.swap(waiting[source].0, waiting[next].0);
                source = next;
            }
        };
        move_item(&mut self.rows, from, to);
        // 置顶可能让已就绪的任务排到核对中的任务前。排序与启动状态一并保存后才发出请求。
        if let Err(error) = self.commit_submission() {
            move_item(&mut self.rows, to, from);
            self.notice = Some(format!("{error:#}"));
            return false;
        }
        true
    }

    pub fn pause_all(&mut self) {
        let mut changed = false;
        for row in &mut self.rows {
            let state = row.file.state;
            row.pause();
            changed |= state != row.file.state;
        }
        if changed {
            self.list_changed();
            self.save();
        }
    }
    pub fn resume_all(&mut self) {
        let mut changed = false;
        for row in &mut self.rows {
            let state = row.file.state;
            if matches!(state, State::Paused | State::Pausing | State::Reconnecting) {
                row.resume();
                changed |= state != row.file.state;
            }
        }
        if changed {
            self.schedule();
        }
    }
    pub fn redownload(&mut self, id: usize) -> Result<usize> {
        let original = &self
            .find(id)
            .context(tr("任务不存在", "Download not found"))?
            .file;
        ensure!(
            original.state == State::Complete,
            tr(
                "只能重新下载已完成的文件",
                "Only completed files can be downloaded again"
            )
        );
        let path = crate::files::copy_path(&original.path, |p| {
            self.rows.iter().any(|r| r.file.path == p)
        })?;
        self.add(FileTask {
            url: original.url.clone(),
            path,
            state: State::Waiting,
            limit: original.limit,
            connections: original.connections,
            ramp: original.ramp,
            saved: 0,
            total: 0,
            segments: (0, 0),
            may_restart: false,
            error: String::new(),
            issue: None,
            pending_url: None,
            log: TaskLog::default(),
            schedule: Schedule::default(),
        })?
        .context(tr(
            "保存位置已被占用，请更换文件名",
            "This location is in use. Choose another file name.",
        ))
    }
    pub fn adjust(&mut self, id: usize, connections: usize, limit: u64) -> Result<()> {
        let settings = Controls::new(connections, limit)?;
        let row = self
            .change(id)
            .context(tr("找不到此任务", "Download not found"))?;
        ensure!(
            row.file.state != State::Pausing,
            tr("正在保存进度", "Saving progress")
        );
        ensure!(
            row.file.state != State::Complete
                && !row
                    .running
                    .as_ref()
                    .is_some_and(|run| run.control.is_closed()),
            tr("任务已经结束", "This transfer has ended")
        );
        let before = row.file.clone();
        row.file.connections = connections;
        row.file.limit = limit;
        row.file.record(local_format!(
            "调整并发上限为 {connections} 路，限速 {limit} KiB/s（0 为不限速）",
            "Connections {connections} · Limit {limit} KiB/s (0 = unlimited)"
        ));
        if let Err(error) = self.write() {
            self.change(id).unwrap().file = before;
            return Err(error.context(tr("任务历史保存失败", "Could not save history")));
        }
        if let Some(run) = self.change(id).and_then(|r| r.running.as_mut()) {
            run.control.send_replace(settings);
            run.eta = Estimate::default();
        }
        Ok(())
    }

    pub fn set_schedule(&mut self, id: usize, plan: Schedule) -> Result<()> {
        let row = self
            .change(id)
            .context(tr("任务不存在", "Download not found"))?;
        ensure!(
            row.file.state != State::Complete,
            tr("任务已完成", "Download complete")
        );
        ensure!(
            !row.file.state.active() || plan.start.is_none(),
            tr(
                "任务已启动，请先暂停再修改开始时间",
                "Pause the download to change the start time"
            )
        );
        let before = row.file.clone();
        row.set_schedule(plan);
        self.commit_edit(id, before)
    }

    pub fn renew(&mut self, id: usize, url: Url) -> Result<()> {
        let row = self
            .change(id)
            .context(tr("任务不存在", "Download not found"))?;
        ensure!(
            matches!(row.file.state, State::Failed | State::Paused),
            tr("请先暂停任务", "Pause the download first")
        );
        ensure!(
            boltflow::is_hls(&url) == boltflow::is_hls(&Url::parse(&row.file.url)?),
            tr("请输入相同类型的下载链接", "Enter a link of the same type")
        );
        let before = row.file.clone();
        row.file.pending_url = Some(url.to_string());
        row.resume();
        self.commit_edit(id, before)
    }

    fn commit_edit(&mut self, id: usize, before: FileTask) -> Result<()> {
        if let Err(error) = self.commit_submission() {
            self.change(id).unwrap().file = before;
            return Err(error);
        }
        Ok(())
    }

    fn prepare_starts(&mut self) -> Vec<PlannedStart> {
        let mut starts = Vec::new();
        let active = self.rows.iter().filter(|r| r.running.is_some()).count();
        let mut available = self.preferences.behavior.parallel.saturating_sub(active);
        for (index, item) in self
            .rows
            .iter_mut()
            .enumerate()
            .rev()
            .filter(|(_, r)| r.file.state == State::Waiting)
            // 前面的断点尚未核对时，后面的普通任务不能越过它占用并发名额。
            .take_while(|(_, r)| !r.checking)
        {
            if available == 0 {
                break;
            }
            if item
                .file
                .schedule
                .stop
                .is_some_and(|stop| stop <= plan::now())
            {
                continue;
            }
            let before = item.file.clone();
            let request = match item.prepare_start() {
                Ok(request) => {
                    available -= 1;
                    Some(request)
                }
                Err(e) => {
                    item.fail(e);
                    None
                }
            };
            starts.push(PlannedStart {
                index,
                before,
                request,
            });
        }
        starts
    }

    fn dispatch(&mut self, starts: Vec<PlannedStart>) {
        for start in starts {
            let row = &mut self.rows[start.index];
            if let Some((url, settings)) = start.request {
                row.start(
                    url,
                    settings,
                    &self.runtime,
                    &self.preferences.network,
                    self.bandwidth.clone(),
                    self.wake.clone(),
                );
            } else {
                self.start_failures.push(row.file.name());
            }
        }
    }

    // 新增和编辑必须先成功写回历史，失败时不发出请求，表单仍可原样重试。
    fn commit_submission(&mut self) -> Result<()> {
        let starts = self.prepare_starts();
        if let Err(error) = self.write() {
            for start in starts {
                self.rows[start.index].file = start.before;
            }
            return Err(error.context(tr("任务历史保存失败", "Could not save history")));
        }
        self.dispatch(starts);
        self.list_changed();
        Ok(())
    }

    pub fn schedule(&mut self) -> bool {
        // 已接收的任务仍可在历史目录暂时不可写时完成，错误由 save 展示。
        let starts = self.prepare_starts();
        self.dispatch(starts);
        self.list_changed();
        self.save()
    }
    fn list_changed(&mut self) {
        self.list_revision += 1;
        self.wake.notify_one();
    }

    // 只有在增删、排序或状态改变后重建索引，正常进度采样不访问已结束的历史。
    fn refresh_poll_rows(&mut self) {
        let revision = (self.list_revision, self.rows.len());
        if self.poll_revision == Some(revision) {
            return;
        }
        self.poll_rows.clear();
        self.poll_rows
            .extend(self.rows.iter().enumerate().filter_map(|(i, row)| {
                (row.running.is_some()
                    || row.file.schedule.stop.is_some()
                    || matches!(row.file.state, State::Scheduled | State::Reconnecting))
                .then_some(i)
            }));
        self.poll_revision = Some(revision);
    }

    pub fn transfer_summary(&self) -> TransferSummary {
        let mut count = 0;
        let mut speed = 0.0;
        let mut next_retry = None;
        let mut add = |row: &Row| {
            if row.file.state.active() {
                count += 1;
                speed += row.speed;
            } else if let Some(seconds) = row.reconnect_seconds() {
                next_retry = Some(next_retry.map_or(seconds, |old: u64| old.min(seconds)));
            }
        };
        if self.poll_revision == Some((self.list_revision, self.rows.len())) {
            self.poll_rows.iter().for_each(|&i| add(&self.rows[i]));
        } else {
            self.rows.iter().for_each(add);
        }
        TransferSummary {
            active: count,
            speed: speed as u64,
            next_retry,
        }
    }

    pub fn poll_delay(&self, visible: bool) -> Option<Duration> {
        if self.poll_revision != Some((self.list_revision, self.rows.len())) {
            return Some(Duration::ZERO);
        }
        let mut delay = self
            .history_retry
            .as_ref()
            .and_then(|retry| retry.at)
            .map(|at| at.saturating_duration_since(Instant::now()));
        for &i in &self.poll_rows {
            let row = &self.rows[i];
            let step = if row.running.is_some() && visible {
                let frame = Duration::from_millis(250);
                return Some(delay.map_or(frame, |remaining| remaining.min(frame)));
            } else if row.file.state == State::Reconnecting
                && let Some(at) = row.reconnect_at
            {
                at.saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(1))
            } else {
                // 计划使用系统墙钟，后台采样也只需跟随一秒一次的速度统计。
                Duration::from_secs(1)
            };
            delay = Some(delay.map_or(step, |d: Duration| d.min(step)));
        }
        delay
    }

    pub fn tick(&mut self) -> (bool, Completions) {
        if self.shutting_down {
            return (false, Completions::default());
        }
        let maintenance = self.collect_maintenance(false);
        let list_changed = self.poll_revision != Some((self.list_revision, self.rows.len()));
        self.refresh_poll_rows();
        let now = plan::now();
        let mut dirty = maintenance;
        let mut changed = false;
        let action = self.preferences.behavior.after_download;
        let mut completed = Completions::default();
        for &i in &self.poll_rows {
            let row = &mut self.rows[i];
            // 无其他下载时也需刷新重连倒计时。只更新显示，不写历史或另开定时器。
            dirty |= row.file.state == State::Reconnecting;
            if row.running.is_some() {
                dirty = true;
                let pausing = row.file.state == State::Pausing;
                let transitioned = row.poll(self.preferences.behavior.reconnect);
                if transitioned && !pausing && row.file.state == State::Failed {
                    completed.failed.push(row.file.name());
                }
                if transitioned && row.file.state == State::Complete {
                    completed.names.push(row.file.name());
                    if action == AfterDownload::OpenFolder
                        && let Some(folder) = row.file.path.parent()
                        && self.opened_folders.insert(folder.to_owned())
                    {
                        completed.folders.push(folder.to_owned());
                    }
                }
                changed |= transitioned;
            }
            if row.file.schedule.stop.is_some_and(|at| at <= now) {
                row.pause();
                row.file.schedule = Schedule::default();
                row.file
                    .record(tr("已到计划暂停时间", "Paused as scheduled"));
                changed = true;
            } else if (row.file.state == State::Scheduled
                && row.file.schedule.start.is_some_and(|at| at <= now))
                || (row.file.state == State::Reconnecting
                    && row.reconnect_at.is_some_and(|at| Instant::now() >= at))
            {
                row.file.state = State::Waiting;
                row.reconnect_at = None;
                row.file.schedule.start = None;
                changed = true;
            }
        }
        let saved = changed && self.schedule();
        if !changed
            && let Some(retry) = &self.history_retry
            && retry.at.is_some_and(|at| at <= Instant::now())
        {
            self.save_with_retry(retry.attempt);
            dirty = true;
        }
        completed.failed.append(&mut self.start_failures);
        // 等本轮状态转换、定时调度和保存结束后再判断。排队、暂停、失败均不算完成。
        completed.quit = saved
            && action == AfterDownload::Quit
            && completed.failed.is_empty()
            && !completed.names.is_empty()
            && self.rows.iter().all(|r| r.file.state == State::Complete);
        // 并发数为 1 时，同批文件也可能相隔多轮完成。
        if (changed || list_changed)
            && !self.opened_folders.is_empty()
            && !self.rows.iter().any(|r| {
                r.file.state.active()
                    || matches!(r.file.state, State::Waiting | State::Reconnecting)
            })
        {
            self.opened_folders.clear();
        }
        (dirty || changed || !completed.failed.is_empty(), completed)
    }

    // 不再派发新任务，先同时发送暂停，等已完成的区间、发布结果和清理结果汇合后只保存一次。
    fn prepare_exit(&mut self) -> Option<ExitWork> {
        if self.shutting_down {
            return None;
        }
        self.shutting_down = true;
        self.recovery = None;
        let mut active = false;
        for row in &self.rows {
            if let Some(run) = &row.running {
                active = true;
                run.control.send_modify(|control| control.paused = true);
            }
        }
        self.save_pending_settings();
        self.clear_undo();
        if !active && !self.needs_save && self.cleaning.is_empty() {
            return None;
        }
        Some(ExitWork {
            file: self.file.clone(),
            cleaning: std::mem::take(&mut self.cleaning),
            history: History {
                folder: self.folder.clone(),
                defaults: self.defaults,
                preferences: self.preferences.clone(),
                tasks: std::mem::take(&mut self.rows),
                cleanup: std::mem::take(&mut self.startup_cleanup),
                cleanup_errors: self.cleanup_errors,
            },
        })
    }

    pub(crate) fn shutdown(&mut self) -> impl Future<Output = ()> + use<> {
        // 收尾交给独立的阻塞工作线程；GPUI 等待到期也不会取消磁盘写入。
        let deadline = Instant::now() + (EXIT_BUDGET - EXIT_SAVE_MARGIN);
        let finished = self.exit_signal.take();
        let work = self.prepare_exit();
        if self.settings_dirty
            && let Some(tx) = &finished
        {
            let _ = tx.send(
                tr(
                    "设置保存失败，请检查数据目录的写入权限和可用空间。",
                    "Settings could not be saved. Check folder access and available space.",
                )
                .into(),
            );
        }
        let job = work.map(|work| {
            self.runtime.spawn_blocking(move || {
                if let Some(warning) = work.finish(deadline)
                    && let Some(tx) = &finished
                {
                    let _ = tx.send(warning);
                }
                drop(finished);
            })
        });
        async move {
            if let Some(job) = job {
                let _ = job.await;
            }
        }
    }
}

struct ExitWork {
    file: PathBuf,
    history: History<Vec<Row>>,
    cleaning: Vec<Cleaning>,
}

impl ExitWork {
    fn finish(mut self, deadline: Instant) -> Option<String> {
        let unconfirmed = self.collect_transfers(deadline);
        let saved = self.save_after_cleanup(deadline);
        if unconfirmed == 0 {
            return saved;
        }
        let warning = local_format!(
            "{unconfirmed} 项下载尚未确认最后进度，下次启动时会核对断点。",
            "Final progress is unconfirmed for {unconfirmed} downloads. Checkpoints will be checked on startup."
        );
        Some(match saved {
            Some(error) => format!("{error}\n{warning}"),
            None => warning,
        })
    }

    fn collect_transfers(&mut self, deadline: Instant) -> usize {
        let reconnect = self.history.preferences.behavior.reconnect;
        let mut unconfirmed = 0;
        for row in &mut self.history.tasks {
            let Some(run) = row.running.take() else {
                continue;
            };
            // 前面的慢盘耗尽预算后，后面已经就绪的完成消息仍能立即取出。
            let outcome = run
                .finish
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .ok();
            if run
                .stats
                .accepted
                .load(std::sync::atomic::Ordering::Acquire)
                && let Some(url) = row.file.pending_url.take()
            {
                row.file.url = url;
                row.file.record(tr("已更新下载链接", "URL updated"));
            }
            match outcome {
                Some(Ok(Outcome::Complete(size))) => row.complete(size),
                Some(Err(error)) => row.transfer_failed(error, reconnect),
                Some(Ok(Outcome::Paused { saved, resumable })) => {
                    // 仅退出引发的暂停保留 Running，启动偏好决定是否自动恢复。
                    if resumable {
                        row.file.saved = saved;
                    }
                    if row.file.state == State::Pausing {
                        row.file.state = if run.resume_after_pause {
                            State::Waiting
                        } else {
                            State::Paused
                        };
                    }
                }
                None => unconfirmed += 1, // 保留原恢复意图，不能仅凭同名文件推断已完成。
            }
        }
        unconfirmed
    }

    fn save_after_cleanup(mut self, deadline: Instant) -> Option<String> {
        for job in self.cleaning {
            self.history.cleanup_errors += job.wait_until(deadline);
        }
        persistence::save_final(&self.file, &self.history)
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        if let Some(mut work) = self.prepare_exit() {
            // 析构可能在下载运行时内发生，只取已有终态。清理在独立阻塞线程中进行。
            let now = Instant::now();
            work.collect_transfers(now);
            if let Some(warning) = work.save_after_cleanup(now + (EXIT_BUDGET - EXIT_SAVE_MARGIN)) {
                eprintln!("{warning}");
            }
        }
    }
}
pub fn suggested_name(url: &Url) -> String {
    let leaf = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .unwrap_or("");
    let text = percent_encoding::percent_decode_str(leaf).decode_utf8_lossy();
    let cleaned: String = text
        .chars()
        .map(|c| {
            if "\\/:*?\"<>|".contains(c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    match cleaned.trim_matches([' ', '.']) {
        "" => "download.bin".into(),
        s => s.to_string(),
    }
}
