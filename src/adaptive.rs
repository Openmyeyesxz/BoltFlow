//! 单个分段任务的并发控制。只调整下一批请求的名额，不拆分或取消在途区间。
use std::time::Duration;
use tokio::time::Instant;

// 新连接有建连成本，先等待一秒，再比较完整窗口的总吞吐。
const SETTLE: Duration = Duration::from_secs(1);
const WINDOW: Duration = Duration::from_secs(3);
const HOLD: Duration = Duration::from_secs(15);
const MAX_HOLD: Duration = Duration::from_secs(120);

/// 本次传输采用过的并发目标。不包含文件末尾自然减少的在途数。
#[derive(Clone, Copy, Debug)]
pub struct ConnectionStats {
    pub min: usize,
    pub max: usize,
    pub changes: usize,
}

#[derive(Clone, Copy)]
struct Sample {
    speed: f64,
    latency: Option<Duration>,
}

impl Sample {
    fn delayed(self, previous: Self) -> bool {
        // 忽略毫秒量级的相对波动。只有相对和绝对增幅都明显才算响应恶化。
        matches!((self.latency, previous.latency), (Some(now), Some(old))
            if now > old * 2 && now > old + Duration::from_millis(100))
    }
}

pub(crate) struct Adaptive {
    slots: usize,
    pub stats: ConnectionStats,
    since: Option<(Instant, u64)>,
    sample_at: Instant,
    headers: Duration,
    responses: u32,
    baseline: Option<Sample>,
    trial: Option<(usize, Sample)>,
    probe_at: Instant,
    hold: Duration,
    try_fewer: bool,
    degraded: bool,
    ceiling: Option<u64>,
}

impl Adaptive {
    pub fn new(now: Instant, max: usize, ceiling: Option<u64>) -> Self {
        let slots = max.min(crate::DEFAULT_CONNECTIONS);
        Self {
            slots,
            stats: ConnectionStats {
                min: slots,
                max: slots,
                changes: 0,
            },
            since: None,
            sample_at: now + SETTLE,
            headers: Duration::ZERO,
            responses: 0,
            baseline: None,
            trial: None,
            probe_at: now,
            hold: HOLD,
            try_fewer: false,
            degraded: false,
            ceiling,
        }
    }

    pub fn response(&mut self, headers: Duration) {
        self.headers += headers;
        self.responses += 1;
    }

    fn set_slots(&mut self, slots: usize, now: Instant) {
        if self.slots != slots {
            self.slots = slots;
            self.stats.min = self.stats.min.min(slots);
            self.stats.max = self.stats.max.max(slots);
            self.stats.changes += 1;
        }
        self.since = None;
        self.sample_at = now + SETTLE;
        self.baseline = None;
        self.degraded = false;
    }

    // 429/503 的并发上限及 Retry-After 由调度器统一维护。其他失败先退一路。
    // 同批错误只退一次，重试回滚的字节不能参与下一次测速。
    pub fn retry(&mut self, now: Instant, delay: Duration, busy: bool, cap: usize) {
        let mut slots = self.slots;
        if let Some((before, _)) = self.trial.take() {
            slots = slots.min(before);
        }
        if !busy && self.since.is_some() {
            slots = slots.saturating_sub(1).max(1);
        }
        self.set_slots(slots.min(cap), now + delay);
        self.try_fewer = false;
        self.probe_at = self.probe_at.max(now + delay + HOLD);
    }

    pub fn update(
        &mut self,
        now: Instant,
        received: u64,
        limit: usize,
        ceiling: Option<u64>,
        running: usize,
        pending_bytes: u64,
    ) -> (usize, Option<Instant>) {
        // 实时调整连接上限或限速时废弃旧对照，避免回退到已经不允许的档位。
        if self.slots > limit
            || self.trial.is_some_and(|(n, _)| n > limit)
            || self.ceiling != ceiling
        {
            self.ceiling = ceiling;
            self.trial = None;
            self.set_slots(self.slots.min(limit), now);
        }
        if limit == 1 || pending_bytes == 0 || running > self.slots {
            // 等待多出的请求写完。排空期间观测到的速度不能归给更低的并发。
            self.since = None;
            self.sample_at = now + SETTLE;
            return (self.slots, None);
        }
        if now >= self.sample_at {
            let latency = self.headers.checked_div(self.responses);
            self.headers = Duration::ZERO;
            self.responses = 0;
            self.sample_at = now + WINDOW;
            if let Some((start, bytes)) = self.since.replace((now, received)) {
                let speed = received.saturating_sub(bytes) as f64 / (now - start).as_secs_f64();
                self.evaluate(now, Sample { speed, latency }, limit, pending_bytes);
            }
        }
        (self.slots, Some(self.sample_at))
    }

    fn evaluate(&mut self, now: Instant, sample: Sample, limit: usize, pending_bytes: u64) {
        if let Some((before, reference)) = self.trial.take() {
            // 增加连接必须带来明显收益。减连接只在几乎不损失吞吐时保留。
            let increase = self.slots > before;
            let gain = sample.speed / reference.speed;
            let keep = if increase {
                gain >= 1.08 && (!sample.delayed(reference) || gain >= 1.25)
            } else {
                gain >= 0.97
            };
            self.try_fewer = if keep { !increase } else { increase };
            if !keep {
                self.set_slots(before, now);
                self.probe_at = now + self.hold;
                self.hold = (self.hold * 2).min(MAX_HOLD);
            } else {
                self.baseline = Some(sample);
                self.hold = HOLD;
                self.probe_at = if increase && self.slots < limit {
                    now + WINDOW
                } else {
                    now + HOLD
                };
            }
            return;
        }
        if sample.speed == 0.0
            || (pending_bytes as f64) < sample.speed * (2 * WINDOW + SETTLE).as_secs_f64()
        {
            return;
        }

        let reference = self.baseline.unwrap_or(sample);
        let delayed = sample.delayed(reference);
        let slow = sample.speed < reference.speed * 0.75;
        // 单个低速窗口不触发增减，也不拿它作为低基线夸大下一档的增益。
        if (delayed || slow) && !self.degraded {
            self.degraded = true;
            return;
        }
        let persistent = self.degraded && (delayed || slow);
        self.degraded = delayed || slow;
        let smoothed = Sample {
            speed: reference.speed * 0.75 + sample.speed * 0.25,
            latency: match (reference.latency, sample.latency) {
                (Some(old), Some(new)) => Some((old * 3 + new) / 4),
                (a, b) => b.or(a),
            },
        };
        self.baseline = Some(smoothed);
        if now < self.probe_at && !persistent {
            return;
        }
        let limited = self.ceiling.is_some_and(|c| sample.speed >= c as f64 * 0.9);
        let fewer = limited || delayed || self.slots == limit || (self.try_fewer && !persistent);
        let candidate = if fewer && self.slots > 1 {
            self.slots - (self.slots / 4).max(1)
        } else if !limited && !delayed {
            (self.slots + (self.slots / 2).max(1)).min(limit)
        } else {
            return;
        };
        // 确认网络已经变化时重新建立对照，其余时候平滑小幅抖动。
        let before = if persistent { sample } else { smoothed };
        self.trial = Some((self.slots, before));
        self.set_slots(candidate, now);
    }
}
