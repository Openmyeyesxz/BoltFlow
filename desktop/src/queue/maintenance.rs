//! 文件系统工作在阻塞线程池执行。队列只在有结果时被唤醒，按任务 ID 接收核对结果。
use super::*;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, AtomicUsize},
};

struct Checked {
    id: usize,
    checkpoint: Result<Option<boltflow::CheckpointInfo>>,
}

pub(super) struct Recovery {
    rx: mpsc::Receiver<Vec<Checked>>,
    // 启动时 ID 就是下标。仅在用户改变队列顺序后按需建立索引，核对结束即释放。
    positions: HashMap<usize, usize>,
    revision: Option<u64>,
}

pub(super) struct Cleaning {
    files: Arc<[Cleanup]>,
    done: mpsc::Receiver<()>,
    progress: Arc<CleanupProgress>,
}

#[derive(Default)]
struct CleanupProgress {
    confirmed: AtomicUsize,
    stop: AtomicBool,
}

impl Cleaning {
    fn unconfirmed(&self) -> usize {
        self.files.len() - self.progress.confirmed.load(Relaxed)
    }

    pub(super) fn wait_until(self, deadline: Instant) -> usize {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if self.done.recv_timeout(remaining).is_err() {
            // 超时后只保留未确认数，不把删除授权带到下一次运行。
            self.progress.stop.store(true, Relaxed);
        }
        self.unconfirmed()
    }
}

// 优先交付首页和首批并发名额，最后一个等待项不和后面的暂停历史凑批。
fn deliver_recovery(count: usize, buffered: usize, waiting: usize, parallel: usize) -> bool {
    count <= 3.max(waiting.min(parallel)) || count == waiting || buffered == 128
}

impl Cleanup {
    fn path(&self) -> &Path {
        match self {
            Self::Local { path, .. } | Self::Partial { path, .. } => path,
        }
    }
}

impl Queue {
    pub fn start_maintenance(&mut self) {
        let cleanup = std::mem::take(&mut self.startup_cleanup);
        self.finish_cleanup(cleanup);
        // 要自动恢复的任务按派发顺序核对；其余任务按列表顺序，先交付首页的三项。
        let mut todo: Vec<_> = self
            .rows
            .iter()
            .rev()
            .filter(|r| r.checking && r.file.state == State::Waiting)
            .map(|r| (r.id, r.file.path.clone()))
            .collect();
        let waiting = todo.len();
        let parallel = self.preferences.behavior.parallel;
        todo.extend(
            self.rows
                .iter()
                .filter(|r| r.checking && r.file.state != State::Waiting)
                .map(|r| (r.id, r.file.path.clone())),
        );
        if !todo.is_empty() {
            let (tx, rx) = mpsc::channel();
            self.recovery = Some(Recovery {
                rx,
                positions: HashMap::new(),
                revision: None,
            });
            let wake = self.wake.clone();
            self.runtime.spawn_blocking(move || {
                let mut results = Vec::new();
                for (index, (id, path)) in todo.into_iter().enumerate() {
                    results.push(Checked {
                        id,
                        checkpoint: boltflow::recover_checkpoint(&path),
                    });
                    if deliver_recovery(index + 1, results.len(), waiting, parallel) {
                        if tx.send(std::mem::take(&mut results)).is_err() {
                            return;
                        }
                        wake.notify_one();
                    }
                }
                if !results.is_empty() {
                    let _ = tx.send(results);
                }
                drop(tx);
                wake.notify_one();
            });
        }
        self.dispatch_ready(false);
    }

    // 并发已满时后续断点核对不产生派发，不应为每一批重写历史。
    fn dispatch_ready(&mut self, cleanup_finished: bool) {
        let starts = self.prepare_starts();
        if !starts.is_empty() {
            self.dispatch(starts);
            self.list_changed();
            self.save();
        } else if cleanup_finished {
            self.save();
        }
    }

    pub(super) fn collect_maintenance(&mut self, wait: bool) -> bool {
        let mut redraw = false;
        let mut schedule = false;
        let mut failed = 0;
        while let Some(recovery) = &mut self.recovery {
            let Some(batch) = receive(&recovery.rx, wait) else {
                break;
            };
            let Ok(batch) = batch else {
                self.recovery = None;
                break;
            };
            for result in batch {
                let id = result.id;
                let row = if self.rows.get(id).is_some_and(|r| r.id == id) {
                    Some(&mut self.rows[id])
                } else {
                    if recovery.revision != Some(self.list_revision) {
                        recovery.positions.clear();
                        recovery
                            .positions
                            .extend(self.rows.iter().enumerate().map(|(i, row)| (row.id, i)));
                        recovery.revision = Some(self.list_revision);
                    }
                    recovery
                        .positions
                        .get(&id)
                        .and_then(|i| self.rows.get_mut(*i))
                        .or_else(|| {
                            self.removed
                                .as_mut()?
                                .entries
                                .iter_mut()
                                .find(|(_, r)| r.id == id)
                                .map(|(_, r)| r)
                        })
                };
                let Some(row) = row else { continue };
                if !row.checking || row.running.is_some() {
                    continue;
                }
                row.checking = false;
                let f = &mut row.file;
                schedule |= f.state == State::Waiting;
                redraw = true;
                let info = match result.checkpoint {
                    Ok(info) => info,
                    Err(err)
                        if err
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                    {
                        None
                    }
                    Err(err) => {
                        // 目录被占用或暂不可读时保留上次保存值，真正续传仍须引擎验证。
                        row.resumable = None;
                        self.notice
                            .get_or_insert_with(|| format!("{} · {err}", f.name()));
                        continue;
                    }
                };
                let old = (f.saved, f.total, f.pending_url.is_some());
                if f.apply_checkpoint(info).is_err() {
                    f.saved = 0;
                }
                self.needs_save |= old != (f.saved, f.total, f.pending_url.is_some());
                row.received = f.saved;
                row.resumable = (f.saved > 0).then_some(true);
            }
        }
        let before = self.cleaning.len();
        self.cleaning.retain(|job| {
            if receive(&job.done, wait).is_none() {
                return true;
            }
            failed += job.unconfirmed();
            false
        });
        if failed > 0 {
            self.cleanup_errors += failed;
            self.needs_save = true;
            redraw = true;
        }
        let cleanup_finished = self.cleaning.len() != before;
        if (schedule || cleanup_finished) && !self.shutting_down {
            self.dispatch_ready(cleanup_finished);
        }
        redraw
    }

    pub fn current_notice(&self) -> Option<String> {
        if self.notice.is_some() || self.cleanup_errors == 0 {
            return self.notice.clone();
        }
        let errors = self.cleanup_errors;
        Some(local_format!(
            "{errors} 项未能确认删除，请检查文件是否已更改、被占用或仍有关联任务",
            "Could not confirm deletion of {errors} items. Check for changes, files in use or other downloads."
        ))
    }

    pub fn dismiss_notice(&mut self) {
        if self.notice.take().is_none() && self.cleanup_errors > 0 {
            self.cleanup_errors = 0;
            self.save();
        }
    }

    pub(super) fn pending_cleanups(&self) -> Vec<Cleanup> {
        let mut files = self
            .removed
            .as_ref()
            .map(RemovedRecords::cleanup)
            .unwrap_or_default();
        files.extend(
            self.cleaning
                .iter()
                .flat_map(|job| job.files.iter().cloned()),
        );
        files
    }

    pub(super) fn cleaning_paths(&self) -> impl Iterator<Item = &Path> {
        self.cleaning
            .iter()
            .flat_map(|job| job.files.iter().map(Cleanup::path))
    }

    pub(super) fn finish_cleanup(&mut self, files: Vec<Cleanup>) {
        if files.is_empty() {
            return;
        }
        let mut occupied = HashMap::new();
        for row in self.rows.iter().chain(
            self.removed
                .iter()
                .flat_map(|b| b.entries.iter().map(|(_, r)| r)),
        ) {
            let key = row.file.path.to_string_lossy().to_lowercase();
            *occupied.entry(key).or_insert(false) |= row.file.state != State::Complete;
        }
        let (tx, done) = mpsc::channel();
        let files: Arc<[Cleanup]> = files.into();
        let progress = Arc::new(CleanupProgress::default());
        self.cleaning.push(Cleaning {
            files: files.clone(),
            done,
            progress: progress.clone(),
        });
        let wake = self.wake.clone();
        self.runtime.spawn_blocking(move || {
            for file in &*files {
                if progress.stop.load(Relaxed) {
                    break;
                }
                let in_use = occupied.get(&file.path().to_string_lossy().to_lowercase());
                let result = match file {
                    Cleanup::Partial { .. } if in_use == Some(&true) => Ok(()),
                    Cleanup::Partial {
                        path,
                        url,
                        pending_url,
                    } => boltflow::remove_task_files(path, url, pending_url.as_deref()),
                    Cleanup::Local { .. } if in_use.is_some() => continue,
                    Cleanup::Local { path, completed } => completed.delete_if_unchanged(path),
                };
                if result.is_ok() {
                    progress.confirmed.fetch_add(1, Relaxed);
                }
            }
            let _ = tx.send(());
            wake.notify_one();
        });
    }
}

// 正常运行只取已到达的结果，退出时才等待正在收尾的文件操作。
fn receive<T>(rx: &mpsc::Receiver<T>, wait: bool) -> Option<Result<T, ()>> {
    if wait {
        return Some(rx.recv().map_err(|_| ()));
    }
    match rx.try_recv() {
        Ok(value) => Some(Ok(value)),
        Err(mpsc::TryRecvError::Empty) => None,
        Err(mpsc::TryRecvError::Disconnected) => Some(Err(())),
    }
}
