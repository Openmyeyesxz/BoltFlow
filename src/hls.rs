//! 用 m3u8-rs 解析点播清单。只合并无加密、独立传输的 MPEG-TS 分片。
//! 分片可以并行到达，按列表顺序写入。断点包含连续前缀和并发窗口内已完成的乱序片。
mod checkpoint;
use crate::local_format;
use crate::locale::tr;
use crate::{Issue, Rate, http, storage::Target};
use anyhow::{Context, Result, bail, ensure};
use checkpoint::{Checkpoint, Manifest};
pub(crate) use checkpoint::{STAGING, has_checkpoint, inspect, remove_spooled_parts};
use m3u8_rs::Playlist;
use reqwest::{Client, StatusCode, Url, header};
use std::{
    fs::File,
    io::{Seek, Write},
    sync::{Arc, atomic::Ordering::Relaxed},
};
use tokio::task::JoinSet;

fn resolve(base: &Url, uri: &str) -> Result<Url> {
    let url = base.join(uri.trim())?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none(),
        tr(
            "媒体地址需为不含账号密码的 HTTP(S) 链接",
            "Use an HTTP(S) media link without credentials"
        )
    );
    Ok(url)
}

struct PlaylistResponse {
    url: Url,
    etag: Option<String>,
    modified: Option<String>,
    body: Playlist,
}

async fn playlist(client: &Client, url: &Url) -> Result<PlaylistResponse> {
    let mut response = http::send(client.get(url.clone())).await?;
    ensure!(
        response.status() == StatusCode::OK,
        local_format!(
            "播放列表请求失败，HTTP {}",
            "Playlist request failed · HTTP {}",
            response.status()
        )
    );
    http::check_encoding(&response)?;
    http::check_full_response(&response)?;
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(
            data.len() + chunk.len() <= 8 * 1024 * 1024,
            tr("播放列表超过 8 MiB", "Playlist exceeds 8 MiB")
        );
        data.extend_from_slice(&chunk);
    }
    let text =
        std::str::from_utf8(&data).context(tr("播放列表不是 UTF-8", "Playlist is not UTF-8"))?;
    ensure!(
        text.starts_with("#EXTM3U"),
        tr(
            "链接没有返回 M3U8 播放列表",
            "This URL did not return an M3U8 playlist"
        )
    );
    // 加密、字节范围和初始化段均不能按普通 TS 文件直接合并。
    for line in text.lines().map(str::trim) {
        ensure!(
            !line.starts_with("#EXT-X-KEY:") && !line.starts_with("#EXT-X-SESSION-KEY:"),
            tr("不支持加密媒体清单", "Encrypted playlists are unsupported")
        );
        ensure!(
            !line.starts_with("#EXT-X-MAP:")
                && !line.starts_with("#EXT-X-BYTERANGE:")
                && !line.starts_with("#EXT-X-GAP")
                && !line.starts_with("#EXT-X-PART:"),
            tr(
                "只支持连续的独立 TS 分片",
                "Only continuous, independent TS segments are supported"
            )
        );
    }
    let (rest, parsed) = m3u8_rs::parse_playlist(&data)
        .map_err(|_| anyhow::anyhow!(tr("无法解析播放列表", "Could not parse playlist")))?;
    ensure!(
        rest.iter().all(u8::is_ascii_whitespace),
        tr("播放列表包含未解析内容", "Unrecognized playlist content")
    );
    let tag = |name: header::HeaderName| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    };
    Ok(PlaylistResponse {
        url: response.url().clone(),
        etag: tag(header::ETAG),
        modified: tag(header::LAST_MODIFIED),
        body: parsed,
    })
}

async fn segments(client: &Client, url: &Url, rate: &Rate) -> Result<Manifest> {
    let mut media = http::retry(&rate.progress, || playlist(client, url)).await?;
    if let Playlist::MasterPlaylist(master) = &media.body {
        let variant = master
            .variants
            .iter()
            .filter(|v| !v.is_i_frame && v.audio.is_none() && v.video.is_none())
            .max_by_key(|v| v.bandwidth)
            .context(tr(
                "未找到包含完整音视频的普通清晰度版本",
                "No stream with combined audio and video was found",
            ))?;
        let stream = resolve(&media.url, &variant.uri)?;
        media = http::retry(&rate.progress, || playlist(client, &stream)).await?;
    }
    let Playlist::MediaPlaylist(list) = media.body else {
        bail!(tr(
            "不支持多层主播放列表",
            "Nested master playlists are unsupported"
        ))
    };
    ensure!(
        list.end_list,
        tr(
            "只支持已结束的点播清单，暂不录制直播",
            "Only completed on-demand playlists are supported"
        )
    );
    ensure!(
        !list.i_frames_only && !list.segments.is_empty(),
        tr("没有可下载的普通 TS 分片", "No downloadable TS segments")
    );
    let parts = list
        .segments
        .into_iter()
        .map(|s| {
            ensure!(
                s.key.is_none() && s.map.is_none() && s.byte_range.is_none() && !s.discontinuity,
                tr(
                    "不支持加密、分段范围或不连续的媒体",
                    "Encrypted, byte-range or discontinuous media are unsupported"
                )
            );
            resolve(&media.url, &s.uri)?;
            Ok((s.uri, s.duration))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Manifest {
        source: url.to_string(),
        resolved: media.url.to_string(),
        etag: media.etag,
        modified: media.modified,
        sequence: list.media_sequence,
        parts,
    })
}

async fn part(client: &Client, url: &Url, dir: &std::path::Path, rate: &Rate) -> Result<File> {
    let mut response = http::send(client.get(url.clone())).await?;
    ensure!(
        response.status() == StatusCode::OK,
        local_format!(
            "媒体分片请求失败，HTTP {}",
            "Segment request failed · HTTP {}",
            response.status()
        )
    );
    http::check_encoding(&response)?;
    http::check_full_response(&response)?;
    let mut tmp = tempfile::tempfile_in(dir)?;
    let mut received = 0u64;
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(data)) => data,
            Ok(None) => break,
            Err(e) => {
                if !rate.progress.checking.load(Relaxed) {
                    rate.progress.received.fetch_sub(received, Relaxed);
                }
                return Err(e.without_url().into());
            }
        };
        // HTTP 数据块可跨越 188 字节 TS 包，按分片内偏移检查同步字节。
        let first = ((188 - received % 188) % 188) as usize;
        ensure!(
            chunk.iter().skip(first).step_by(188).all(|v| *v == 0x47),
            tr("分片不是标准 MPEG-TS 数据", "Invalid MPEG-TS data")
        );
        rate.consume(chunk.len()).await;
        tmp.write_all(&chunk)?;
        received += chunk.len() as u64;
    }
    ensure!(
        received > 0 && received % 188 == 0,
        tr("TS 分片为空或不完整", "Empty or incomplete TS segment")
    );
    tmp.rewind()?;
    Ok(tmp)
}

pub(crate) async fn download(
    target: &Target,
    client: Client,
    url: Url,
    rate: Arc<Rate>,
    renew: bool,
) -> Result<u64> {
    let stats = &rate.progress;
    let work = &target.work;
    let mut state = if let Some(mut saved) = Checkpoint::load(target)? {
        ensure!(
            renew || saved.manifest.source == url.as_str(),
            Issue::Version
        );
        saved.restore(stats);
        if !renew && saved.next() == saved.manifest.parts.len() {
            return saved.publish(target, stats);
        }
        let current = segments(&client, &url, &rate).await?;
        if renew {
            // 用户选择「核对并继续」时即使拿到相同清单，也要核对实际分片内容。
            ensure!(saved.manifest.same_timeline(&current), Issue::Version);
            stats.checking.store(true, Relaxed);
            saved.verify(work, &current, &client, &rate).await?;
            stats.checking.store(false, Relaxed);
            if current != saved.manifest {
                saved.replace_manifest(work, current)?;
            }
        } else {
            ensure!(current == saved.manifest, Issue::Version);
        }
        stats
            .accepted
            .store(true, std::sync::atomic::Ordering::Release);
        saved
    } else {
        let state = Checkpoint::new(segments(&client, &url, &rate).await?);
        state.restore(stats);
        state
    };
    state.discard_uncommitted_tail(work)?;
    let base = Url::parse(&state.manifest.resolved)?;
    let mut settings = rate.controls.clone();
    let mut pending = JoinSet::new();
    let mut sent = state.next();
    while state.next() < state.manifest.parts.len() {
        let mut limit = settings.borrow_and_update().connections;
        if renew && state.done() == 0 {
            // 无可比对的旧数据时，先验证第一片，避免其他片抢先接纳无效的新来源。
            limit = 1;
        }
        sent = sent.max(state.next());
        while sent < state.manifest.parts.len() && sent - state.next() < limit {
            let i = sent;
            sent += 1;
            if state.contains(i) {
                continue;
            }
            let url = resolve(&base, &state.manifest.parts[i].0)?;
            let (client, rate, dir) = (client.clone(), rate.clone(), work.clone());
            pending.spawn(async move {
                let mut first = true;
                let data = http::retry(&rate.progress, || {
                    rate.progress.blocks.mark(
                        i,
                        1,
                        if first {
                            crate::Block::Active
                        } else {
                            crate::Block::Retrying
                        },
                    );
                    first = false;
                    part(&client, &url, &dir, &rate)
                })
                .await
                .inspect_err(|_| rate.progress.blocks.mark(i, 1, crate::Block::Failed))?;
                anyhow::Ok((i, data))
            });
        }
        stats.active.store(pending.len(), Relaxed);
        tokio::select! {
            Ok(()) = settings.changed()=>continue,
            Some(value) = pending.join_next()=>{
                let (i,part)=value??;
                state.commit(work, i, part, stats)?;
            }
        }
    }
    state.publish(target, stats)
}
