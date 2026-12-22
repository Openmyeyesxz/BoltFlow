//! 每条逻辑通道独立估速，所有通道共享当前文件的服务端退让窗口。
use crate::RANGE_BYTES;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::Instant;

/// 同一桌面队列按最终地址的协议、主机和端口协调分段。最后一个任务退出即释放窗口。
#[derive(Default)]
pub(crate) struct Origins(Mutex<HashMap<String, Weak<Origin>>>);

impl Origins {
    pub fn get(&self, key: String) -> Arc<Origin> {
        let mut sites = self.0.lock().unwrap();
        if let Some(site) = sites.get(&key).and_then(Weak::upgrade) {
            return site;
        }
        sites.retain(|_, site| site.strong_count() > 0);
        let site = Arc::new(Origin::default());
        sites.insert(key, Arc::downgrade(&site));
        site
    }
}

pub(crate) struct Origin {
    slots: Semaphore,
    resume: Mutex<Instant>,
}

impl Default for Origin {
    fn default() -> Self {
        Self {
            slots: Semaphore::new(32),
            resume: Mutex::new(Instant::now()),
        }
    }
}

impl Origin {
    pub async fn enter(&self) -> SemaphorePermit<'_> {
        let permit = self.slots.acquire().await.expect("open origin semaphore");
        loop {
            let at = *self.resume.lock().unwrap();
            if at <= Instant::now() {
                return permit;
            }
            tokio::time::sleep_until(at).await;
        }
    }

    pub fn defer(&self, delay: Duration) {
        let mut at = self.resume.lock().unwrap();
        *at = (*at).max(Instant::now() + delay);
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Job {
    pub index: u64,
    pub count: usize,
    pub attempt: usize,
}

#[derive(Default, Clone, Copy)]
struct Lane {
    busy: bool,
    speed: f64,
}

pub(crate) struct Scheduler {
    block_bytes: u64,
    lanes: [Lane; 32],
    pending: Vec<(Instant, Job)>,
    cap: usize,
    resume: Instant,
    increase: Instant,
}

impl Scheduler {
    pub fn new(block_bytes: u64) -> Self {
        let now = Instant::now();
        Self {
            block_bytes,
            lanes: [Lane::default(); 32],
            pending: Vec::new(),
            cap: 32,
            resume: now,
            increase: now,
        }
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    pub fn next_retry(&self) -> Option<Instant> {
        self.pending
            .iter()
            .map(|(at, _)| (*at).max(self.resume))
            .min()
    }

    pub fn assign(
        &mut self,
        missing: &mut Vec<u64>,
        desired: usize,
        running: usize,
        range_budget: u64,
        now: Instant,
    ) -> Option<(usize, Job)> {
        let limit = desired.min(self.cap);
        if now < self.resume || running >= limit {
            return None;
        }
        let retry = self.pending.iter().position(|(at, _)| now >= *at);
        // 等待重试的请求保留名额，单路断线时不会向后续区间发起请求。
        if retry.is_none() && (missing.is_empty() || running + self.pending.len() >= limit) {
            return None;
        }
        let (id, lane) = self
            .lanes
            .iter_mut()
            .enumerate()
            .filter(|(_, lane)| !lane.busy)
            .max_by(|(_, a), (_, b)| a.speed.total_cmp(&b.speed))?;
        let job = if let Some(i) = retry {
            self.pending.swap_remove(i).1
        } else {
            let index = missing.pop()?;
            // 目标约半秒的数据量。只合并连续缺口，给其他空闲通道保留工作。
            let goal = (lane.speed * 0.5 / self.block_bytes as f64).round() as usize;
            let maximum = (range_budget.min(RANGE_BYTES) / self.block_bytes).max(1) as usize;
            let budget = goal
                .clamp(1, maximum)
                .min((missing.len() + 1).div_ceil(limit));
            let mut count = 1;
            while count < budget && missing.last() == Some(&(index + count as u64)) {
                missing.pop();
                count += 1;
            }
            Job {
                index,
                count,
                attempt: 0,
            }
        };
        lane.busy = true;
        Some((id, job))
    }

    pub fn complete(&mut self, id: usize, bytes: usize, elapsed: Duration, now: Instant) -> u64 {
        let lane = &mut self.lanes[id];
        lane.busy = false;
        let speed = bytes as f64 / elapsed.as_secs_f64().max(0.001);
        lane.speed = if lane.speed == 0. {
            speed
        } else {
            0.4 * lane.speed + 0.6 * speed
        };
        // 有成功传输后逐路恢复，避免一过冷却时间就再次打满。
        if self.cap < 32 && now >= self.increase {
            self.cap += 1;
            self.increase = now + Duration::from_secs(5);
        }
        lane.speed as u64
    }

    pub fn retry(&mut self, id: usize, mut job: Job, delay: Duration, busy: bool, now: Instant) {
        self.lanes[id] = Lane::default();
        let at = now + delay;
        if busy {
            let active = self.lanes.iter().filter(|l| l.busy).count() + 1;
            self.cap = (active.min(self.cap) / 2).max(1);
            self.resume = self.resume.max(at);
            self.increase = self.resume + Duration::from_secs(5);
        }
        job.attempt += 1;
        self.pending.push((at, job));
    }
}
