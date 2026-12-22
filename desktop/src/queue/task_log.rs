//! 历史日志在 JSON 中仍是字符串数组。平时保留紧凑的原文，查看或追加事件时才展开。
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use std::{borrow::Cow, collections::VecDeque};

const MAX_EVENTS: usize = 30;

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum TaskLog {
    Stored(Box<RawValue>),
    Active(VecDeque<String>),
}

impl Default for TaskLog {
    fn default() -> Self {
        Self::Active(VecDeque::new())
    }
}

impl<'de> Deserialize<'de> for TaskLog {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(de)?;
        let json = raw.get();
        if json == "[]" {
            return Ok(Self::default());
        }
        // 外部导入的中文可能使用 Unicode 转义，按任务还原成 UTF-8，避免长期占用双倍空间。
        if json.contains("\\u") {
            let events: Vec<String> =
                serde_json::from_str(json).map_err(serde::de::Error::custom)?;
            return to_raw_value(&events)
                .map(Self::Stored)
                .map_err(serde::de::Error::custom);
        }
        Ok(Self::Stored(raw))
    }
}

impl TaskLog {
    pub fn entries(&self) -> Cow<'_, VecDeque<String>> {
        match self {
            Self::Active(events) => Cow::Borrowed(events),
            Self::Stored(raw) => Cow::Owned(
                serde_json::from_str(raw.get())
                    .unwrap_or_else(|_| VecDeque::from([raw.get().to_owned()])),
            ),
        }
    }

    pub(super) fn push_back(&mut self, event: String) {
        if matches!(self, Self::Stored(_)) {
            *self = Self::Active(self.entries().into_owned());
        }
        if let Self::Active(events) = self {
            if events.len() >= MAX_EVENTS {
                events.drain(..=events.len() - MAX_EVENTS);
            }
            events.push_back(event);
        }
    }

    // 同一会话中完成的任务也及时释放每条日志独占的字符串缓冲区。
    pub(super) fn compact(&mut self) {
        if let Self::Active(events) = self
            && let Ok(raw) = to_raw_value(events)
        {
            *self = Self::Stored(raw);
        }
    }
}
