//! 各次范围请求必须有匹配的强版本标识、长度和区间。
use crate::local_format;
use crate::locale::tr;
use crate::storage::Validator;
use crate::{BLOCK_BYTES, Progress, Rate, storage::Version};
use anyhow::{Result, ensure};
use reqwest::{Client, Response, StatusCode, Url, header::*};
use std::{
    path::Path,
    sync::atomic::Ordering::Relaxed,
    time::{Duration, SystemTime},
};

pub(crate) enum Source {
    Ranged(Version, bool),
    Stream(Response, bool),
}

pub(crate) fn strong_etag(res: &Response) -> Option<&str> {
    let tag = res.headers().get(ETAG)?.to_str().ok()?;
    let value = tag.strip_prefix('"')?.strip_suffix('"')?;
    (!value.contains('"')).then_some(tag)
}

// RFC 9110 §8.8.2.2、§13.1.5。已有弱 ETag 时不能退回日期形式的 If-Range。
// 采用 60 秒的时钟裕量，使用时间校验的来源只用一个下载通道。
fn validator(response: &Response) -> Option<Validator> {
    let headers = response.headers();
    if headers.contains_key(ETAG) {
        return strong_etag(response).map(|s| Validator::Etag(s.to_owned()));
    }
    let date = httpdate::parse_http_date(headers.get(DATE)?.to_str().ok()?).ok()?;
    let raw = headers.get(LAST_MODIFIED)?.to_str().ok()?;
    let modified = httpdate::parse_http_date(raw).ok()?;
    (date.duration_since(modified).ok()? >= Duration::from_secs(60))
        .then(|| Validator::LastModified(raw.to_owned()))
}

pub(crate) fn check_encoding(response: &Response) -> Result<()> {
    if let Some(encoding) = response.headers().get(CONTENT_ENCODING) {
        ensure!(
            encoding.as_bytes().eq_ignore_ascii_case(b"identity"),
            tr(
                "服务器忽略了 identity 编码请求，无法确认原文件字节位置",
                "Server ignored identity encoding. File offsets are uncertain."
            )
        );
    }
    Ok(())
}

// 部分代理保留 Content-Range 却将 206 改写成 200。此时只有长度和区间都
// 明确覆盖整个文件，才能按完整响应处理，避免把探测的单个字节发布为成品。
pub(crate) fn check_full_response(response: &Response) -> Result<()> {
    if response.status() == StatusCode::OK
        && let Some(range) = response.headers().get(CONTENT_RANGE)
    {
        ensure!(
            response.content_length().is_some_and(|len| {
                len > 0 && range == format!("bytes 0-{}/{len}", len - 1).as_str()
            }),
            crate::Issue::Version
        );
    }
    Ok(())
}


#[derive(Debug)]
struct Busy(StatusCode, Option<Duration>);
impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&local_format!(
            "服务器暂时不可用，HTTP {}",
            "Server unavailable · HTTP {}",
            self.0
        ))
    }
}
impl std::error::Error for Busy {}

fn retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    Some(
        httpdate::parse_http_date(value)
            .ok()?
            .duration_since(SystemTime::now())
            .unwrap_or_default(),
    )
}

pub(crate) async fn send(request: reqwest::RequestBuilder) -> Result<Response> {
    let response = request
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    if matches!(
        response.status().as_u16(),
        408 | 429 | 500 | 502 | 503 | 504
    ) {
        let delay = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(retry_after);
        return Err(Busy(response.status(), delay).into());
    }
    // 416 交给范围探测继续判断空文件和单流回退。
    if response.status() != StatusCode::RANGE_NOT_SATISFIABLE
        && (response.status().is_client_error() || response.status().is_server_error())
    {
        return Err(crate::Issue::Http(response.status().as_u16()).into());
    }
    Ok(response)
}

pub(crate) fn busy_status(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<Busy>().map(|e| e.0.as_u16())
}

// 429、503 表明服务端当前承载能力有限，分段调度器将让整个任务退让。
pub(crate) fn congestion(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Busy>()
        .is_some_and(|e| matches!(e.0.as_u16(), 429 | 503))
}

pub(crate) fn retry_delay(error: &anyhow::Error, attempt: usize) -> Option<Duration> {
    let delay = Duration::from_millis(*[500, 1000, 2000].get(attempt)?);
    if let Some(busy) = error.downcast_ref::<Busy>() {
        let delay = delay.max(busy.1.unwrap_or_default());
        return (delay <= Duration::from_secs(60)).then_some(delay);
    }
    error
        .downcast_ref::<reqwest::Error>()
        .filter(|e| {
            e.is_timeout() || e.is_connect() || e.is_body() || e.is_decode() || e.is_request()
        })
        .map(|_| delay)
}

// 按单个 GET 计算重试预算。认证、内容版本、响应区间或文件系统错误均直接上报。
pub(crate) async fn retry<T, F: Future<Output = Result<T>>>(
    progress: &Progress,
    mut operation: impl FnMut() -> F,
) -> Result<T> {
    let mut attempt = 0;
    loop {
        let err = match operation().await {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        let Some(delay) = retry_delay(&err, attempt) else {
            return Err(err);
        };
        attempt += 1;
        progress.retries.fetch_add(1, Relaxed);
        tokio::time::sleep(delay).await;
    }
}

// 预览只读这个响应的头部，正式下载在必要时才另发完整 GET。
pub(crate) async fn first_response(client: &Client, url: &Url) -> Result<Response> {
    let response = send(client.get(url.clone()).header(RANGE, "bytes=0-0")).await?;
    check_encoding(&response)?;
    ensure!(
        matches!(
            response.status(),
            StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE
        ),
        local_format!(
            "探测失败，HTTP {}",
            "Probe failed · HTTP {}",
            response.status()
        )
    );
    Ok(response)
}

/// 206 的 Content-Length 只是探测字节数。
pub(crate) fn resource_size(response: &Response) -> (Option<u64>, Option<Validator>) {
    match response.status() {
        StatusCode::OK if check_full_response(response).is_err() => (None, None),
        StatusCode::OK => (response.content_length(), None),
        StatusCode::PARTIAL_CONTENT => {
            let length = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|s| s.to_str().ok())
                .and_then(|s| s.strip_prefix("bytes 0-0/"))
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|n| *n > 0);
            (length, length.and_then(|_| validator(response)))
        }
        // 空文件也可能返回 416。
        _ => (
            (response
                .headers()
                .get(CONTENT_RANGE)
                .is_some_and(|v| v == "bytes */0"))
            .then_some(0),
            None,
        ),
    }
}

pub(crate) async fn probe(
    client: &Client,
    url: &Url,
    output: &Path,
    progress: &Progress,
) -> Result<Source> {
    let response = retry(progress, || first_response(client, url)).await?;
    if response.status() == StatusCode::OK {
        if check_full_response(&response).is_ok() {
            let allow_html =
                crate::metadata::check_type(&response, crate::metadata::is_html(output))?;
            return Ok(Source::Stream(response, allow_html));
        }
        // 探测响应只是部分内容，和没有可靠版本标识的 206 一样，改发无 Range 的 GET。
    } else if let (Some(length), Some(validator)) = resource_size(&response) {
        let allow_html = crate::metadata::check_type(&response, crate::metadata::is_html(output))?;
        return Ok(Source::Ranged(
            Version {
                source: url.to_string(),
                resolved: response.url().to_string(),
                validator,
                length,
                block_bytes: BLOCK_BYTES,
            },
            allow_html,
        ));
    }
    drop(response);
    let response = retry(progress, || send(client.get(url.clone()))).await?;
    ensure!(
        response.status() == StatusCode::OK,
        local_format!(
            "单流下载失败，HTTP {}",
            "Single stream failed · HTTP {}",
            response.status()
        )
    );
    check_encoding(&response)?;
    check_full_response(&response)?;
    let allow_html = crate::metadata::check_type(&response, crate::metadata::is_html(output))?;
    Ok(Source::Stream(response, allow_html))
}

// 先核对来源、文件版本和范围，再将正文交给写盘或换链核对流程。
pub(crate) async fn range_response(
    client: &Client,
    version: &Version,
    index: u64,
    count: usize,
) -> Result<Response> {
    let start = version.range(index).0;
    let end = version.range(index + count as u64 - 1).1;
    let interval = format!("{start}-{}", end - 1);
    let response = send(
        client
            .get(&version.resolved)
            .header(RANGE, format!("bytes={interval}"))
            .header(IF_RANGE, version.validator.value()),
    )
    .await?;
    ensure!(
        response.status() == StatusCode::PARTIAL_CONTENT,
        local_format!(
            "分段请求返回 HTTP {}，已停止合并，保留已保存的分块",
            "Range request returned HTTP {}. Saved blocks kept.",
            response.status()
        )
    );
    check_encoding(&response)?;
    ensure!(
        response.url().as_str() == version.resolved
            && validator(&response).as_ref() == Some(&version.validator),
        tr("分块来源或版本已变化", "Block source or version changed")
    );
    let expected = format!("bytes {interval}/{}", version.length);
    ensure!(
        response
            .headers()
            .get(CONTENT_RANGE)
            .is_some_and(|v| v == expected.as_str()),
        tr(
            "Content-Range 与请求区间不符",
            "Content-Range does not match the requested range"
        )
    );
    ensure!(
        response.content_length().is_none_or(|n| n == end - start),
        tr("分块长度不符", "Unexpected block size")
    );
    Ok(response)
}

// 更新链接时只请求已保存的连续区间，仍对每个响应核对版本和范围。
pub(crate) async fn reference_range(
    client: &Client,
    version: &Version,
    index: u64,
    count: usize,
    rate: &Rate,
    site: &crate::scheduler::Origin,
) -> Result<Vec<u8>> {
    retry(&rate.progress, || async {
        let _permit = site.enter().await;
        let mut response = range_response(client, version, index, count)
            .await
            .inspect_err(|e| {
                if congestion(e)
                    && let Some(delay) = retry_delay(e, 0)
                {
                    site.defer(delay);
                }
            })?;
        let start = version.range(index).0;
        let end = version.range(index + count as u64 - 1).1;
        let len = (end - start) as usize;
        let mut data = Vec::with_capacity(len);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            ensure!(
                chunk.len() <= len - data.len(),
                tr("响应超出请求区间", "Response exceeds the requested range")
            );
            rate.consume(chunk.len()).await;
            data.extend_from_slice(&chunk);
        }
        ensure!(data.len() == len, tr("分块未收完整", "Incomplete block"));
        Ok(data)
    })
    .await
}
