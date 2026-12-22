//! Linux 批量下载输入。按行和列的原始顺序提取 HTTP(S) 直链，保留首次出现的原文。
use anyhow::{Context, Result, ensure};
use reqwest::Url;
use std::{collections::HashSet, fs, path::Path};

pub fn read_urls(path: &Path) -> Result<Vec<String>> {
    let input = fs::read_to_string(path).with_context(|| {
        format!(
            "无法读取链接文件 {}，请确认文件可读且为 UTF-8",
            path.display()
        )
    })?;
    let text = input.trim_start_matches('\u{feff}');
    let delimiter = match path.extension().and_then(|s| s.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("csv") => Some(b','),
        Some(ext) if ext.eq_ignore_ascii_case("tsv") => Some(b'\t'),
        _ => None,
    };
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut collect = |field: &str, line: u64| -> Result<()> {
        for (offset, row) in field.lines().enumerate() {
            for raw in links(row) {
                let number = line + offset as u64;
                let mut url = Url::parse(raw)
                    .with_context(|| format!("第 {number} 行的 HTTP(S) 链接无效"))?;
                ensure!(
                    url.host().is_some()
                        && raw
                            .split_once("://")
                            .is_some_and(|(_, rest)| !rest.starts_with('/')),
                    "第 {number} 行的链接缺少主机名"
                );
                ensure!(
                    url.username().is_empty() && url.password().is_none(),
                    "第 {number} 行的链接含有账号密码，请移除后重试"
                );
                // 去重键与引擎一致。保留查询参数的顺序与编码，避免改变签名链接。
                url.set_fragment(None);
                if seen.insert(url) {
                    urls.push(raw.to_owned());
                }
            }
        }
        Ok(())
    };

    if let Some(delimiter) = delimiter {
        // 沿用桌面端的 csv 解析规则。带引号的逗号、双引号和多行字段交由 csv 处理。
        let mut reader = csv::ReaderBuilder::new()
            .has_headers(false)
            .flexible(true)
            .delimiter(delimiter)
            .trim(csv::Trim::All)
            .from_reader(text.as_bytes());
        for record in reader.records() {
            let record = record.with_context(|| format!("无法解析表格 {}", path.display()))?;
            if record.get(0).is_some_and(is_comment) {
                continue;
            }
            let line = record.position().map_or(1, |position| position.line());
            // 表头和普通说明字段不以网址开头。无表头、多链接列也按相同顺序读取。
            for field in &record {
                collect(field, line)?;
            }
        }
    } else {
        collect(text, 1)?;
    }
    ensure!(
        !urls.is_empty(),
        "链接文件 {} 中没有可下载的 HTTP(S) 链接",
        path.display()
    );
    Ok(urls)
}

fn is_comment(s: &str) -> bool {
    s.starts_with('#') || s.starts_with("//")
}

fn is_web(s: &str) -> bool {
    s.get(..7)
        .is_some_and(|v| v.eq_ignore_ascii_case("http://"))
        || s.get(..8)
            .is_some_and(|v| v.eq_ignore_ascii_case("https://"))
}

fn links(line: &str) -> impl Iterator<Item = &str> {
    let mut words = line
        .split_whitespace()
        .take_while(|s| !is_comment(s))
        .peekable();
    let mut remaining = None;
    std::iter::from_fn(move || {
        loop {
            let word = remaining.take().or_else(|| words.next())?;
            // 只识别独立地址或标注后的地址，跳过 FTP 和普通文字。
            let mut raw = word;
            if !is_web(word) && !word.starts_with(['"', '\'', '<', '(', '[']) {
                raw = word.split_once(['：', ':', '=']).map_or(word, |(_, v)| v);
            }
            for (open, close) in [('"', '"'), ('\'', '\''), ('<', '>'), ('(', ')'), ('[', ']')] {
                if let Some(inner) = raw.strip_prefix(open).and_then(|v| v.strip_suffix(close)) {
                    raw = inner;
                    break;
                }
            }
            if !is_web(raw) {
                continue;
            }
            // 只在分隔符后紧跟另一个地址时切分。a,b、O'Reilly 和 %2C 都保持原样。
            for (i, symbol) in raw.match_indices([',', ';', '，', '；', '、']) {
                let after = &raw[i + symbol.len()..];
                if is_web(after) {
                    remaining = Some(after);
                    return Some(&raw[..i]);
                }
                if after.is_empty() && words.peek().is_some_and(|v| is_web(v)) {
                    return Some(&raw[..i]);
                }
            }
            return Some(raw);
        }
    })
}
