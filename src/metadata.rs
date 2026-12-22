//! HTTP 文件信息在内存中提取，不建立目标文件、锁或断点目录。
use crate::{Network, http, is_hls, normalize_url};
use anyhow::{Result, ensure};
use percent_encoding::percent_decode_str;
use reqwest::{
    Response, StatusCode, Url,
    header::{CONTENT_DISPOSITION, CONTENT_TYPE},
};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct FileInfo {
    pub filename: Option<String>,
    pub size: Option<u64>,
    pub resumable: bool,
    pub may_restart: bool,
}

/// 只接受最后一个文件名分量，丢弃路径和 Windows 保留设备名。
fn leaf(raw: &str) -> Option<String> {
    let name = raw.rsplit(['/', '\\']).next()?.trim();
    let stem = name.split('.').next()?.trim_end().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(
            stem.as_bytes(),
            [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
        );
    if name.is_empty()
        || name.ends_with('.')
        || reserved
        || name.encode_utf16().count() > 255
        || name
            .chars()
            .any(|c| c.is_control() || r#"<>:"|?*"#.contains(c))
    {
        return None;
    }
    Some(name.to_owned())
}

fn url_name(url: &Url) -> Option<String> {
    leaf(
        &percent_decode_str(url.path_segments()?.next_back()?)
            .decode_utf8()
            .ok()?,
    )
}

fn disposition(raw: &str) -> Option<String> {
    // Content-Disposition 与 MIME 参数使用相同的分号和引号语法，交给 mime 解析。
    let params: mime::Mime = format!("application/{}", raw.trim()).parse().ok()?;
    params
        .get_param("filename*")
        .and_then(|value| {
            let mut parts = value.as_str().splitn(3, '\'');
            if !parts.next()?.eq_ignore_ascii_case("utf-8") {
                return None;
            }
            parts.next()?; // 语言标签
            leaf(&percent_decode_str(parts.next()?).decode_utf8().ok()?)
        })
        .or_else(|| params.get_param("filename").and_then(|v| leaf(v.as_str())))
}

pub(crate) fn is_html(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "htm" | "html" | "xhtml" | "shtml"
            )
        })
}

/// 明确保存网页或服务端明确提供附件时，允许下载 HTML 文件。
pub(crate) fn check_type(response: &Response, requested_html: bool) -> Result<bool> {
    let attachment = response
        .headers()
        .get(CONTENT_DISPOSITION)
        .and_then(|h| std::str::from_utf8(h.as_bytes()).ok())
        .is_some_and(|s| {
            s.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("attachment")
        });
    let allow_html = requested_html || attachment;
    let html = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.split(';').next())
        .is_some_and(|s| {
            let ty = s.trim();
            ty.eq_ignore_ascii_case("text/html") || ty.eq_ignore_ascii_case("application/xhtml+xml")
        });
    ensure!(allow_html || !html, crate::Issue::WebPage);
    Ok(allow_html)
}

// 单流与分段共用前缀上限，不扫描正文里可能合法包含的网页片段。
pub(crate) const PREFIX_BYTES: usize = 8 * 1024;

pub(crate) fn check_prefix(bytes: &[u8]) -> Result<()> {
    let bytes = bytes[..bytes.len().min(PREFIX_BYTES)].trim_ascii_start();
    let mut text = bytes
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(bytes)
        .trim_ascii_start();
    // 网关可能在登录页前插入多段注释。注释内的标签不代表文档类型；
    // 若本次只收到半段注释，等下一批字节补全后再判定。
    while let Some(comment) = text.strip_prefix(b"<!--") {
        let Some(end) = comment.windows(3).position(|part| part == b"-->") else {
            return Ok(());
        };
        text = comment[end + 3..].trim_ascii_start();
    }
    for marker in [b"<!doctype html".as_slice(), b"<html", b"<head", b"<body"] {
        if text
            .get(..marker.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(marker))
            && text
                .get(marker.len())
                .is_some_and(|b| *b == b'>' || b.is_ascii_whitespace())
        {
            anyhow::bail!(crate::Issue::WebPage);
        }
    }
    Ok(())
}

fn info(url: &Url, response: &Response) -> Result<FileInfo> {
    let (size, validator) = http::resource_size(response);
    let original = url_name(url);
    let requested_html = original
        .as_deref()
        .is_some_and(|name| is_html(Path::new(name)));
    let (header, allow_html) = if response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
        (None, requested_html)
    } else {
        let allowed = check_type(response, requested_html)?;
        let name = response
            .headers()
            .get(CONTENT_DISPOSITION)
            .and_then(|h| std::str::from_utf8(h.as_bytes()).ok())
            .and_then(disposition);
        (name, allowed)
    };
    let filename = header.or_else(|| url_name(response.url())).or(original);
    // 最终输出后缀会影响正文检查。重定向与 inline 推断的网页名不能代替用户授权。
    ensure!(
        allow_html
            || !filename
                .as_deref()
                .is_some_and(|name| is_html(Path::new(name))),
        crate::Issue::WebPage
    );
    Ok(FileInfo {
        filename,
        size,
        resumable: validator.is_some(),
        may_restart: response.status() == StatusCode::OK
            && size.is_some_and(|n| n > 0)
            && http::strong_etag(response).is_some(),
    })
}

/// HLS 预览只说明点播分片的保存能力，不预取媒体内容。
pub async fn inspect(url: Url, network: Network) -> Result<FileInfo> {
    let url = normalize_url(url)?;
    if is_hls(&url) {
        let filename = url_name(&url).and_then(|name| {
            let stem = Path::new(&name).file_stem()?.to_str()?;
            leaf(&format!("{stem}.ts"))
        });
        return Ok(FileInfo {
            filename,
            size: None,
            resumable: true,
            may_restart: false,
        });
    }
    let response = http::first_response(&network.client()?, &url).await?;
    info(&url, &response)
}
