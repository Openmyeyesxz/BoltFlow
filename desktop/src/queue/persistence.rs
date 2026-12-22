//! 设置和历史独立保存。正常读取只解析主文件，损坏时保留原文，再尝试上一版和可读任务。
use super::*;
use serde::de::{DeserializeOwned, IgnoredAny, MapAccess, SeqAccess, Visitor};
use std::fmt;

const IN_MEMORY_HISTORY_BYTES: u64 = 16 * 1024 * 1024;

fn encode(file: &Path, value: &impl Serialize) -> Result<tempfile::NamedTempFile> {
    let dir = file.parent().context("Missing profile directory")?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    {
        let mut writer = BufWriter::with_capacity(HISTORY_BUFFER, &mut tmp);
        serde_json::to_writer(&mut writer, value)?;
        writer.flush()?;
    }
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

pub(super) fn write_json(file: &Path, value: &impl Serialize) -> Result<()> {
    let tmp = encode(file, value)?;
    let backup = file.with_extension("json.bak");
    let existing = file.try_exists()?;
    if existing {
        // 先链接旧文件，等主文件原子替换后它就是独立的上一版。非 NTFS 卷可改用复制。
        let link = tmp.path().with_extension("previous");
        if fs::hard_link(file, &link).is_ok() {
            tempfile::TempPath::try_from_path(link)?.persist(&backup)?;
        } else {
            copy_backup(file, &backup)?;
        }
    }
    tmp.persist(file)?;
    if !existing && !backup.is_file() {
        // 第一次没有可轮换的旧文件。主文件已提交，备用副本失败不能回滚已生效的操作。
        let _ = copy_backup(file, &backup);
    }
    Ok(())
}

fn copy_backup(source: &Path, backup: &Path) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(backup.parent().unwrap())?;
    std::io::copy(&mut File::open(source)?, &mut temp)?;
    temp.persist(backup)?;
    Ok(())
}

pub(super) fn save_final(path: &Path, history: &impl Serialize) -> Option<String> {
    write_json(path, history).err()?;
    // 主文件被占用时仍可在同目录留下完整快照。下次启动先尝试提交这次收尾结果。
    let pending = path.with_extension("json.pending");
    let saved = encode(path, history)
        .and_then(|tmp| Ok(tmp.persist(&pending)?))
        .is_ok();
    let reason = if saved {
        tr(
            "任务历史未能写回，已另存恢复副本。下次启动会自动恢复。",
            "Could not replace the history. A recovery copy was saved for the next launch.",
        )
    } else {
        tr(
            "无法保存任务历史和恢复副本。请检查磁盘空间及目录权限。",
            "History and recovery copy could not be saved. Check disk space and folder access.",
        )
    };
    Some(format!("{reason}\n{}", path.display()))
}

fn decode<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let input = File::open(path)?;
    let size = input.metadata()?.len();
    if size <= IN_MEMORY_HISTORY_BYTES {
        use std::io::Read;
        let mut bytes = Vec::with_capacity(size as usize);
        input
            .take(IN_MEMORY_HISTORY_BYTES + 1)
            .read_to_end(&mut bytes)?;
        return Ok(serde_json::from_slice(&bytes)?);
    }
    Ok(serde_json::from_reader(BufReader::with_capacity(
        HISTORY_BUFFER,
        input,
    ))?)
}

// 占用、权限和设备错误不能当作空配置。只标记解析失败的文件，写回前保留原路径。
fn try_read<T: DeserializeOwned>(
    file: &Path,
    valid: impl Fn(&T) -> bool,
) -> Result<(Option<T>, Option<PathBuf>)> {
    if !file.try_exists()? {
        return Ok((None, None));
    }
    match decode(file) {
        Ok(value) if valid(&value) => return Ok((Some(value), None)),
        Ok(_) => {}
        Err(error)
            if error
                .downcast_ref::<serde_json::Error>()
                .is_some_and(|e| !e.is_io()) => {}
        Err(error) => return Err(error),
    }
    Ok((None, Some(file.to_owned())))
}

fn archive_name(file: &Path) -> PathBuf {
    let mut damaged = file.as_os_str().to_owned();
    damaged.push(format!(
        ".corrupt-{}",
        chrono::Utc::now().format("%Y%m%d-%H%M%S%f")
    ));
    PathBuf::from(damaged)
}

// 先完整写出恢复结果，确认原文另存成功后再替换。恢复失败可以在下次启动继续，
// 损坏的主文件也不会经由普通轮换覆盖正常备份。
fn repair(file: &Path, value: &impl Serialize, damaged: bool) -> Result<()> {
    let tmp = encode(file, value)?;
    if damaged {
        let archive = archive_name(file);
        if fs::hard_link(file, &archive).is_err() {
            copy_backup(file, &archive)?;
        }
    }
    tmp.persist(file)?;
    let backup = file.with_extension("json.bak");
    if !backup.try_exists()? {
        let _ = copy_backup(file, &backup);
    }
    Ok(())
}

fn archive_invalid(file: Option<PathBuf>) -> Result<()> {
    if let Some(file) = file {
        fs::rename(&file, archive_name(&file))?;
    }
    Ok(())
}

fn valid_options(defaults: Defaults, prefs: &Preferences) -> bool {
    (1..=8).contains(&prefs.behavior.parallel)
        && prefs.behavior.global_kib.checked_mul(1024).is_some()
        && Controls::new(defaults.connections, defaults.limit).is_ok()
        && prefs.network.validate().is_ok()
}

impl History {

    fn empty() -> Result<Self> {
        Ok(Self {
            folder: dirs::download_dir()
                .or_else(dirs::home_dir)
                .context(tr("请选择保存目录", "Choose a download folder"))?,
            defaults: Defaults::default(),
            preferences: Preferences::default(),
            tasks: Vec::new(),
            cleanup: Vec::new(),
            cleanup_errors: 0,
        })
    }

    pub(super) fn restore(file: &Path) -> Result<(Self, Option<String>)> {
        let pending = file.with_extension("json.pending");
        let (deferred, damaged_pending) = try_read::<Self>(&pending, |_| true)?;
        let (current, damaged) = try_read::<Self>(file, |_| true)?;
        let mut restored = false;
        let mut recovered_tasks = false;
        let mut history = if let Some(saved) = deferred {
            // 上次退出时主文件被占用，先恢复最后收到的结果再允许新任务启动。
            if damaged.is_some() {
                repair(file, &saved, true)?;
            } else {
                write_json(file, &saved)?;
            }
            fs::remove_file(&pending)?;
            restored = true;
            saved
        } else if let Some(current) = current {
            current
        } else {
            let (backup, bad_backup) =
                try_read::<Self>(&file.with_extension("json.bak"), |_| true)?;
            recovered_tasks = backup.is_some() || damaged.is_some() || bad_backup.is_some();
            archive_invalid(bad_backup)?;
            if let Some(backup) = backup {
                backup
            } else {
                let mut fallback = Self::empty()?;
                if let Some(source) = &damaged {
                    fallback.tasks = salvage_tasks(source)?;
                }
                fallback
            }
        };
        let config = file.with_file_name("settings.json");
        let valid = |s: &Settings| {
            !s.folder.as_os_str().is_empty() && valid_options(s.defaults, &s.preferences)
        };
        let (mut settings, bad_config) = try_read::<Settings>(&config, valid)?;
        let mut recovered_settings = bad_config.is_some();
        if settings.is_none() {
            let (backup, bad_backup) =
                try_read::<Settings>(&config.with_extension("json.bak"), valid)?;
            recovered_settings |= backup.is_some() || bad_backup.is_some();
            archive_invalid(bad_backup)?;
            settings = backup;
        }
        if let Some(s) = settings {
            history.folder = s.folder;
            history.defaults = s.defaults;
            history.preferences = s.preferences;
        } else if history.folder.as_os_str().is_empty()
            || !valid_options(history.defaults, &history.preferences)
        {
            let empty = Self::empty()?;
            history.folder = empty.folder;
            history.preferences = empty.preferences;
            history.defaults = empty.defaults;
            recovered_settings = true;
        }

        if recovered_tasks {
            // 旧副本可能包含用户后来移除的任务或已撤销的删除请求，严禁重放。
            history.cleanup.clear();
            for task in &mut history.tasks {
                if task.state != State::Complete {
                    task.state = State::Paused;
                }
            }
            repair(file, &history, damaged.is_some())?;
        }
        if recovered_settings {
            let settings = Settings {
                folder: history.folder.clone(),
                defaults: history.defaults,
                preferences: history.preferences.clone(),
            };
            repair(&config, &settings, bad_config.is_some())?;
        }
        let english = history.preferences.behavior.english;
        let notice = if recovered_tasks {
            let n = history.tasks.len();
            Some(match (english, n) {
                (true, 0) => {
                    "No history entries could be restored. Download files were kept.".into()
                }
                (false, 0) => "未找到可恢复的任务记录，已保留下载文件和断点。".into(),
                (true, _) => format!("Recovered {n} entries. Unfinished downloads are paused."),
                (false, _) => format!("已恢复 {n} 条记录，未完成的任务已暂停，请核对后继续。"),
            })
        } else if recovered_settings {
            Some(
                if english {
                    "Restored download settings. Check your folder and transfer limits."
                } else {
                    "已恢复下载设置，请核对保存目录和限速。"
                }
                .into(),
            )
        } else if damaged_pending.is_some() {
            Some(
                if english {
                    "The last recovery copy was damaged. Check your downloads."
                } else {
                    "上次退出时的恢复副本已损坏，请核对任务进度。"
                }
                .into(),
            )
        } else if restored {
            Some(
                if english {
                    "Recovered the last session."
                } else {
                    "已恢复上次退出时未能写回的任务记录。"
                }
                .into(),
            )
        } else {
            None
        };
        archive_invalid(damaged_pending)?;
        Ok((history, notice))
    }
}

// 仅在主文件损坏且没有完整备份时使用。按 JSON 结构读取 tasks 数组，
// 从尾部截断的记录只保留已完整解码的行，单条字段损坏不影响其他任务。
fn salvage_tasks(file: &Path) -> Result<Vec<FileTask>> {
    struct Tasks<'a>(&'a mut Vec<FileTask>);
    impl<'de> Visitor<'de> for Tasks<'_> {
        type Value = ();
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("download history")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            while let Some(key) = map.next_key::<String>()? {
                if key == "tasks" {
                    return map.next_value_seed(self);
                }
                map.next_value::<IgnoredAny>()?;
            }
            Ok(())
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while let Some(raw) = seq.next_element::<Box<serde_json::value::RawValue>>()? {
                if let Ok(task) = serde_json::from_str(raw.get()) {
                    self.0.push(task);
                }
            }
            Ok(())
        }
    }
    impl<'de> serde::de::DeserializeSeed<'de> for Tasks<'_> {
        type Value = ();
        fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
            de.deserialize_seq(self)
        }
    }
    let mut rows = Vec::new();
    let input = BufReader::with_capacity(HISTORY_BUFFER, File::open(file)?);
    let mut de = serde_json::Deserializer::from_reader(input);
    let _ = serde::Deserializer::deserialize_map(&mut de, Tasks(&mut rows));
    Ok(rows)
}
