//! 一次性本地计划。磁盘上记录 UTC 秒，跨日和夏令时转换由 chrono 处理。
use anyhow::{Context, Result, ensure};
use boltflow::locale::tr;
use chrono::{DateTime, Local, NaiveDateTime, NaiveTime, TimeZone};
use serde::{Deserialize, Serialize};

pub fn now() -> i64 {
    Local::now().timestamp()
}

pub fn display(timestamp: i64) -> String {
    DateTime::from_timestamp(timestamp, 0)
        .map(|v| v.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Default, Serialize, Deserialize, Debug)]
pub struct Schedule {
    pub start: Option<i64>,
    pub stop: Option<i64>,
}

fn parse_time(text: &str, after: i64) -> Result<Option<i64>> {
    let raw = text.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let local = if let Ok(t) = NaiveTime::parse_from_str(raw, "%H:%M") {
        let current = Local
            .timestamp_opt(after, 0)
            .single()
            .context(tr("无效的参考时间", "Invalid reference time"))?
            .naive_local();
        let mut date = current.date();
        if date.and_time(t) <= current {
            date = date
                .succ_opt()
                .context(tr("超出日期范围", "Date out of range"))?;
        }
        date.and_time(t)
    } else {
        NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M").context(tr(
            "请输入 HH:MM 或 YYYY-MM-DD HH:MM",
            "Use HH:MM or YYYY-MM-DD HH:MM",
        ))?
    };
    let ts = Local
        .from_local_datetime(&local)
        .single()
        .context(tr(
            "此时间重复或不存在，请换一个时间",
            "This local time is ambiguous or unavailable. Choose another time.",
        ))?
        .timestamp();
    ensure!(
        ts > after,
        tr(
            "定时时间必须晚于当前时间或开始时间",
            "Choose a future start time and a later stop time."
        )
    );
    Ok(Some(ts))
}

impl Schedule {
    pub fn parse(start: &str, stop: &str) -> Result<Self> {
        let base = now();
        let start = parse_time(start, base)?;
        let stop = parse_time(stop, start.unwrap_or(base))?;
        Ok(Self { start, stop })
    }
}
