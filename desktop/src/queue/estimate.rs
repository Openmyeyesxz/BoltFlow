//! 按实际收到的字节和经过的时间估算剩余秒数。仅为活动传输保存采样状态。
use std::time::{Duration, Instant};

pub(super) const SAMPLE_INTERVAL: Duration = Duration::from_millis(900);
const STALE_AFTER: Duration = Duration::from_secs(3);
const HALF_LIFE_SECONDS: f64 = 2.0;

#[derive(Default)]
pub(super) struct Estimate {
    anchor: Option<(Instant, u64)>,
    bytes_per_second: f64,
    pub(super) seconds: Option<u64>,
}

impl Estimate {
    pub(super) fn observe(&mut self, now: Instant, received: u64, total: u64) {
        if received >= total {
            *self = Self::default();
            return;
        }
        let Some((last, previous)) = self.anchor else {
            self.anchor = Some((now, received));
            return;
        };
        let elapsed = now.saturating_duration_since(last);
        if received < previous || elapsed >= STALE_AFTER {
            // 回退、长时间无进展或电脑休眠后，重新建立采样基线。
            *self = Self {
                anchor: Some((now, received)),
                ..Self::default()
            };
            return;
        }
        if elapsed < SAMPLE_INTERVAL || received == previous {
            return;
        }
        self.anchor = Some((now, received));
        let dt = elapsed.as_secs_f64();
        let rate = (received - previous) as f64 / dt;
        // 权重由时间间隔决定，前台与托盘用相同的半衰期。短暂停顿也计入本次耗时。
        if self.bytes_per_second == 0.0 {
            self.bytes_per_second = rate;
        } else {
            let weight = 1.0 - (-dt / HALF_LIFE_SECONDS).exp2();
            self.bytes_per_second += weight * (rate - self.bytes_per_second);
        }
        let remaining = ((total - received) as f64 / self.bytes_per_second).ceil() as u64;
        // 正常倒计时直接更新。微小的向上跳动暂不显示，持续降速时允许修正。
        if let Some(shown) = self.seconds
            && remaining > shown
            && remaining - shown <= (shown / 100).clamp(1, 15)
        {
            return;
        }
        self.seconds = Some(remaining);
    }
}
