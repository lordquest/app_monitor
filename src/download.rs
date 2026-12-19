//! Resumable HTTP downloader.
//!
//! Design notes:
//! * bytes go to `<name>.part`; the file is renamed only after it is complete and
//!   (when GitHub published a digest) SHA-256 verified;
//! * a `.part` left behind by a cancelled/paused task is resumed with `Range`
//!   on the next run, which is also how "暂停 → 继续" works;
//! * files of 4 MiB+ that answer `Range` are fetched as parallel segments
//!   (`PartMeta` v2 records each segment's progress, so resume stays per-segment);
//! * GitHub release assets first race the official URL against mirror prefixes on
//!   a 128 KiB range probe and keep the fastest valid source (206, same size, same
//!   leading bytes); a mirror segment that fails switches back to the official URL
//!   for its remaining bytes, and the final SHA-256 is always checked;
//! * progress is pushed to the UI at most ~7 times per second.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fs2::FileExt;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;

use crate::http::{self, Http};

/// Network chunks are often only a few KiB. Writing each one separately turns a
/// fast download into thousands of tiny filesystem operations; keep a larger
/// batch in memory and persist it in one write. The tail is flushed on every
/// exit path so `downloaded` remains a safe `Range` resume offset.
const WRITE_BUFFER_SIZE: usize = 256 * 1024;

#[derive(Clone, Debug)]
pub struct DlSpec {
    pub id: String,
    #[allow(dead_code)]
    pub track_id: String,
    pub app: String,
    pub version: String,
    pub file: String,
    pub url: String,
    pub dir: PathBuf,
    pub sha256: Option<String>,
    /// Size published by the release metadata, when known. Lets us skip the
    /// Range probe for files clearly too small to benefit from parallel fetches.
    pub size: Option<u64>,
    /// Page the link was found on. Download sites routinely reject a request
    /// without a matching `Referer`, so it travels with the spec.
    pub referer: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Progress {
    pub downloaded: u64,
    pub total: u64,
    pub speed: f64,
}

/// Cooperative stop/pause signal for one download worker.
///
/// `Notify` makes cancellation wake a worker blocked on network I/O immediately;
/// polling an `AtomicBool` alone would wait for the read timeout.
#[derive(Default)]
pub struct DownloadControl {
    cancel: AtomicBool,
    paused: AtomicBool,
    changed: Notify,
}

impl DownloadControl {
    pub fn cancel_now(&self) {
        self.paused.store(false, Ordering::Relaxed);
        self.cancel.store(true, Ordering::Relaxed);
        self.changed.notify_one();
    }

    pub fn pause_now(&self) {
        self.paused.store(true, Ordering::Relaxed);
        self.cancel.store(true, Ordering::Relaxed);
        self.changed.notify_one();
    }

    pub fn is_canceled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
pub enum Outcome {
    Done {
        path: String,
        size: u64,
        sha_ok: Option<bool>,
        sha_actual: Option<String>,
    },
    Canceled {
        paused: bool,
        downloaded: u64,
        total: u64,
    },
    Failed {
        error: String,
        downloaded: u64,
        total: u64,
    },
}

pub async fn run<F>(
    http: &Http,
    spec: &DlSpec,
    control: Arc<DownloadControl>,
    mut on_progress: F,
) -> Outcome
where
    F: FnMut(Progress),
{
    if control.is_canceled() {
        return canceled_outcome(&control, 0, 0);
    }
    let expected = match spec.sha256.as_deref() {
        Some(s) if !s.trim().is_empty() => {
            if !is_sha256(s) {
                return Outcome::Failed {
                    error: "SHA-256 摘要格式错误".into(),
                    downloaded: 0,
                    total: 0,
                };
            }
            Some(s.to_ascii_lowercase())
        }
        _ => None,
    };
    if let Err(e) = tokio::fs::create_dir_all(&spec.dir).await {
        return Outcome::Failed {
            error: format!("无法创建下载目录: {e}"),
            downloaded: 0,
            total: 0,
        };
    }
    let target = match claim_target(&spec.dir, &spec.file, &spec.url, expected.as_deref()).await {
        Ok(t) => t,
        Err(e) => {
            return Outcome::Failed {
                error: format!("无法创建下载文件: {e}"),
                downloaded: 0,
                total: 0,
            }
        }
    };
    // 大文件先试分片并发（GitHub 资产再叠加最快的镜像）；不支持 Range、太小，
    // 或者是从旧版单流断点续传的，原样交给单流循环。
    let target = match try_parallel(
        http,
        spec,
        &control,
        expected.as_deref(),
        target,
        &mut on_progress,
    )
    .await
    {
        Ok(outcome) => return outcome,
        Err(target) => target,
    };
    run_single(http, spec, control, expected, target, on_progress).await
}

async fn run_single<F>(
    http: &Http,
    spec: &DlSpec,
    control: Arc<DownloadControl>,
    expected: Option<String>,
    target: Target,
    mut on_progress: F,
) -> Outcome
where
    F: FnMut(Progress),
{
    let mut last_total;
    let Target {
        final_path,
        part_path,
        mut file,
        resume_len,
        mut meta,
        guard: _guard,
    } = target;
    let mut have = resume_len;
    last_total = meta.as_ref().and_then(|m| m.total).unwrap_or(0);
    log::info!(
        "开始下载 {}（{}），续传偏移 {}",
        spec.app,
        crate::util::redact_url(&spec.url),
        have
    );

    let mut hasher = if expected.is_some() {
        if have > 0 {
            let p = part_path.clone();
            let len = have;
            let prefix = tokio::select! {
                biased;
                _ = control.changed.notified() => return canceled_outcome(&control, have, last_total),
                result = tokio::task::spawn_blocking(move || sha256_prefix(&p, len)) => result,
            };
            match prefix {
                Ok(Ok(h)) => Some(h),
                Ok(Err(e)) => {
                    return Outcome::Failed {
                        error: format!("SHA-256 校验失败：无法读取已有断点（{e})"),
                        downloaded: have,
                        total: last_total,
                    }
                }
                Err(e) => {
                    return Outcome::Failed {
                        error: format!("SHA-256 校验任务异常: {e}"),
                        downloaded: have,
                        total: last_total,
                    }
                }
            }
        } else {
            Some(Sha256::new())
        }
    } else {
        None
    };

    let mut restarted = false;
    let mut attempts = 0u32;
    let mut connect_failures = 0u32;
    let mut http_failures = 0u32;
    let mut stalls = 0u32;
    let mut best = have;
    const MAX_ATTEMPTS: u32 = 20;
    const MAX_STALLS: u32 = 3;
    const MAX_CONNECT_FAILURES: u32 = 4;

    loop {
        if control.is_canceled() {
            return canceled_outcome(&control, have, last_total);
        }
        attempts += 1;
        let mut req = http
            .download_client()
            .get(&spec.url)
            .header(reqwest::header::ACCEPT, "*/*")
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .header(reqwest::header::USER_AGENT, http::UA);
        if let Some(referer) = spec.referer.as_deref().map(crate::util::redact_url) {
            req = req.header(reqwest::header::REFERER, referer);
        }
        if let Some(cookie) = http.cookies_for(&spec.url) {
            req = req.header(reqwest::header::COOKIE, cookie);
        }
        if have > 0 {
            req = req.header(reqwest::header::RANGE, http::range_header(have));
            let validator = meta.as_ref().and_then(|m| {
                m.etag
                    .as_deref()
                    .filter(|v| !v.starts_with("W/"))
                    .or(m.last_modified.as_deref())
            });
            if let Some(validator) = validator {
                req = req.header(reqwest::header::IF_RANGE, validator);
            }
        }
        let resp = tokio::select! {
            biased;
            _ = control.changed.notified() => return canceled_outcome(&control, have, last_total),
            result = req.send() => result,
        };
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                connect_failures += 1;
                let reason = http::describe_reqwest(e);
                if connect_failures < MAX_CONNECT_FAILURES {
                    let wait = (800 * connect_failures as u64).min(2_000);
                    log::warn!("下载请求失败（{reason}），{wait}ms 后重试");
                    if wait_or_cancel(&control, Duration::from_millis(wait)).await {
                        return canceled_outcome(&control, have, last_total);
                    }
                    continue;
                }
                return Outcome::Failed {
                    error: reason,
                    downloaded: have,
                    total: last_total,
                };
            }
        };
        connect_failures = 0;
        let status = resp.status();
        log::debug!(
            "下载响应 {:?} {}",
            resp.version(),
            crate::util::redact_url(resp.url().as_str())
        );
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && !restarted {
            if let Err(e) = file.set_len(0).await {
                return write_error(e, have, last_total);
            }
            if let Err(e) = file.seek(std::io::SeekFrom::Start(0)).await {
                return write_error(e, have, last_total);
            }
            have = 0;
            last_total = 0;
            meta = None;
            if let Some(h) = hasher.as_mut() {
                *h = Sha256::new();
            }
            let _ = tokio::fs::remove_file(part_meta_path(&part_path)).await;
            restarted = true;
            continue;
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            http_failures += 1;
            if http_failures < MAX_CONNECT_FAILURES {
                let wait = http::retry_after(&resp).unwrap_or_else(|| {
                    Duration::from_millis((800 * http_failures as u64).min(2_000))
                });
                log::warn!("下载返回 HTTP {}，等待 {:?} 后重试", status.as_u16(), wait);
                if wait_or_cancel(&control, wait).await {
                    return canceled_outcome(&control, have, last_total);
                }
                continue;
            }
            return Outcome::Failed {
                error: format!("HTTP {}", status.as_u16()),
                downloaded: have,
                total: last_total,
            };
        }
        if status != reqwest::StatusCode::OK && status != reqwest::StatusCode::PARTIAL_CONTENT {
            return Outcome::Failed {
                error: match status.as_u16() {
                    403 => "下载被拒绝（403）：链接可能已过期、需要登录，或被代理/防火墙拦截"
                        .to_string(),
                    404 => "文件不存在（404）：该版本可能已被删除".to_string(),
                    s => format!("HTTP {s}"),
                },
                downloaded: have,
                total: last_total,
            };
        }
        http_failures = 0;
        if let Some(encoding) = resp.headers().get(reqwest::header::CONTENT_ENCODING) {
            let identity = encoding
                .to_str()
                .map(|v| v.trim().eq_ignore_ascii_case("identity"))
                .unwrap_or(false);
            if !identity {
                return Outcome::Failed {
                    error: "服务器返回了压缩编码的下载内容，已中止以保证文件与断点偏移一致".into(),
                    downloaded: have,
                    total: last_total,
                };
            }
        }

        let (total, mut downloaded) = if status == reqwest::StatusCode::PARTIAL_CONTENT {
            let Some(range) = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
            else {
                return Outcome::Failed {
                    error: "服务器返回了无效的 Content-Range".into(),
                    downloaded: have,
                    total: last_total,
                };
            };
            if range.start != have {
                return Outcome::Failed {
                    error: format!(
                        "断点偏移不一致：本地从 {} 续传，服务器从 {} 开始",
                        have, range.start
                    ),
                    downloaded: have,
                    total: last_total,
                };
            }
            if let Some(len) = resp.content_length() {
                if len != range.end - range.start + 1 {
                    return Outcome::Failed {
                        error: "Content-Range 与 Content-Length 不一致".into(),
                        downloaded: have,
                        total: last_total,
                    };
                }
            }
            if meta
                .as_ref()
                .and_then(|m| m.total)
                .is_some_and(|old| old != range.total)
            {
                if restarted {
                    return Outcome::Failed {
                        error: "远端文件大小已变化，不能安全续传旧断点".into(),
                        downloaded: have,
                        total: last_total,
                    };
                }
                if let Err(e) = file.set_len(0).await {
                    return write_error(e, have, last_total);
                }
                if let Err(e) = file.seek(std::io::SeekFrom::Start(0)).await {
                    return write_error(e, have, last_total);
                }
                have = 0;
                last_total = 0;
                meta = None;
                if let Some(h) = hasher.as_mut() {
                    *h = Sha256::new();
                }
                let _ = tokio::fs::remove_file(part_meta_path(&part_path)).await;
                restarted = true;
                continue;
            }
            (range.total, have)
        } else {
            // The server ignored Range (or this is a fresh download).
            if let Err(e) = file.set_len(0).await {
                return write_error(e, have, last_total);
            }
            if let Err(e) = file.seek(std::io::SeekFrom::Start(0)).await {
                return write_error(e, have, last_total);
            }
            have = 0;
            if let Some(h) = hasher.as_mut() {
                *h = Sha256::new();
            }
            (resp.content_length().unwrap_or(0), 0u64)
        };
        last_total = total;
        if status == reqwest::StatusCode::PARTIAL_CONTENT {
            if let Err(e) = file.seek(std::io::SeekFrom::Start(have)).await {
                return write_error(e, have, total);
            }
        }

        let next_meta = PartMeta {
            version: 1,
            url_hash: hash_url(&spec.url),
            sha256: expected.clone(),
            etag: resp
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            last_modified: resp
                .headers()
                .get(reqwest::header::LAST_MODIFIED)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            total: (total > 0).then_some(total),
            segments: None,
        };
        if let Err(e) = write_part_meta(&part_path, &next_meta).await {
            return Outcome::Failed {
                error: format!("写入断点元数据失败: {e}"),
                downloaded: have,
                total,
            };
        }
        meta = Some(next_meta);

        let mut stream = resp.bytes_stream();
        let mut pending = Vec::with_capacity(WRITE_BUFFER_SIZE);
        let mut last_emit = Instant::now();
        let mut win_start = Instant::now();
        let mut win_bytes = 0u64;
        let mut speed = 0f64;
        let mut stream_err: Option<String> = None;
        on_progress(Progress {
            downloaded,
            total,
            speed,
        });

        loop {
            tokio::select! {
                biased;
                _ = control.changed.notified() => {
                    if let Err(e) = flush_write_buffer(&mut file, &mut pending, &mut downloaded, hasher.as_mut()).await {
                        return write_error(e, downloaded, total);
                    }
                    return canceled_outcome(&control, downloaded, total);
                }
                chunk = stream.next() => {
                    let Some(chunk) = chunk else { break };
                    let bytes = match chunk {
                        Ok(b) => b,
                        Err(e) => {
                            stream_err = Some(format!("传输中断: {}", http::describe_reqwest(e)));
                            break;
                        }
                    };
                    pending.extend_from_slice(&bytes);
                    win_bytes += bytes.len() as u64;
                    if pending.len() >= WRITE_BUFFER_SIZE {
                        if let Err(e) = flush_write_buffer(&mut file, &mut pending, &mut downloaded, hasher.as_mut()).await {
                            return write_error(e, downloaded, total);
                        }
                    }
                    if win_start.elapsed() >= Duration::from_millis(500) {
                        speed = win_bytes as f64 / win_start.elapsed().as_secs_f64();
                        win_start = Instant::now();
                        win_bytes = 0;
                    }
                    if last_emit.elapsed() >= Duration::from_millis(140) {
                        last_emit = Instant::now();
                        on_progress(Progress {
                            downloaded: downloaded.saturating_add(pending.len() as u64),
                            total,
                            speed,
                        });
                    }
                }
            }
        }

        if let Err(e) =
            flush_write_buffer(&mut file, &mut pending, &mut downloaded, hasher.as_mut()).await
        {
            return write_error(e, downloaded, total);
        }
        if total > 0 && downloaded > total {
            return Outcome::Failed {
                error: format!("服务器返回的数据超过声明大小（{downloaded}/{total}）"),
                downloaded,
                total,
            };
        }
        let complete = if total > 0 {
            downloaded == total
        } else {
            stream_err.is_none()
        };
        let interrupted = !complete && (stream_err.is_some() || (total > 0 && downloaded < total));
        if interrupted {
            let reason = stream_err.unwrap_or_else(|| {
                format!(
                    "连接提前结束（{}/{}）",
                    crate::util::fmt_bytes(downloaded),
                    crate::util::fmt_bytes(total)
                )
            });
            if downloaded > best {
                best = downloaded;
                stalls = 0;
            } else {
                stalls += 1;
            }
            if stalls < MAX_STALLS && attempts < MAX_ATTEMPTS {
                log::warn!(
                    "{reason}，自动续传（第 {attempts} 次，已到 {}）",
                    crate::util::fmt_bytes(downloaded)
                );
                have = downloaded;
                if wait_or_cancel(
                    &control,
                    Duration::from_millis((400 * attempts as u64).min(2_000)),
                )
                .await
                {
                    return canceled_outcome(&control, downloaded, total);
                }
                continue;
            }
            return Outcome::Failed {
                error: format!(
                    "{reason}；已下载 {}，可点击「继续」断点续传",
                    crate::util::fmt_bytes(downloaded)
                ),
                downloaded,
                total,
            };
        }

        if let Err(e) = file.sync_all().await {
            return Outcome::Failed {
                error: format!("写入磁盘失败: {e}"),
                downloaded,
                total,
            };
        }
        drop(file);
        on_progress(Progress {
            downloaded,
            total,
            speed,
        });

        let mut sha_ok = None;
        let sha_actual = hasher.map(|h| hex::encode(h.finalize()));
        if let (Some(expected), Some(actual)) = (expected.as_ref(), sha_actual.as_ref()) {
            let ok = actual.eq_ignore_ascii_case(expected);
            sha_ok = Some(ok);
            if !ok {
                let _ = tokio::fs::remove_file(&part_path).await;
                let _ = tokio::fs::remove_file(part_meta_path(&part_path)).await;
                return Outcome::Failed {
                    error: "SHA-256 校验失败，文件已删除（可能被截断或篡改）".into(),
                    downloaded,
                    total,
                };
            }
        }

        let published = match publish_no_replace(&part_path, &final_path).await {
            Ok(path) => path,
            Err(e) => {
                return Outcome::Failed {
                    error: format!("发布下载文件失败: {e}"),
                    downloaded,
                    total,
                }
            }
        };
        let _ = tokio::fs::remove_file(part_meta_path(&part_path)).await;
        log::info!(
            "下载完成 {}（{}），SHA-256 {}",
            spec.file,
            crate::util::fmt_bytes(downloaded),
            match sha_ok {
                Some(true) => "通过",
                Some(false) => "不匹配",
                None => "未提供",
            }
        );
        return Outcome::Done {
            path: published.to_string_lossy().to_string(),
            size: downloaded,
            sha_ok,
            sha_actual,
        };
    }
}

// ---------------------------------------------------------------------------
// 分片并发下载 + 下载源测速
// ---------------------------------------------------------------------------

/// 小于这个大小不做分片：先探测、再切片的额外往返不划算。
const PARALLEL_MIN_SIZE: u64 = 4 * 1024 * 1024;
/// 测速时每个源只取开头这么一小段。
const PROBE_BYTES: u64 = 128 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_millis(3000);
/// 一个分片连续失败几次后放弃（镜像失败会先切回官方，不计入这个次数）。
const SEGMENT_MAX_FAILS: u32 = 4;

/// GitHub 资产加速镜像。服务质量波动很大、域名也常换，所以每个都只是「候选」：
/// 下载前实测，只接受 206、文件大小一致、开头字节摘要一致的那个。
const MIRROR_PREFIXES: &[&str] = &[
    "https://gh-proxy.org/",
    "https://gh-proxy.com/",
    "https://ghproxy.imciel.com/",
    "https://ghfast.top/",
    "https://github.moeyy.xyz/",
    "https://ghproxy.cc/",
    "https://gh-proxy.net/",
    "https://gh.ddlc.top/",
];

fn is_github_release(url: &str) -> bool {
    let host = crate::util::host_of(url);
    (host == "github.com" || host == "www.github.com") && url.contains("/releases/download/")
}

/// `AM_NO_MIRROR=1` 关闭镜像测速（官方多连接仍然保留）。
fn mirrors_enabled() -> bool {
    match std::env::var("AM_NO_MIRROR") {
        Ok(v) => {
            let v = v.trim();
            v.is_empty() || v == "0" || v.eq_ignore_ascii_case("false")
        }
        Err(_) => true,
    }
}

/// 候选下载源：官方在前；只有 GitHub 资产才追加镜像。
/// 「是否允许走镜像」还要求有 SHA-256：镜像经第三方转发，下完必须能校验。
fn source_candidates(url: &str, allow_mirrors: bool) -> Vec<String> {
    let mut out = vec![url.to_string()];
    if allow_mirrors && is_github_release(url) {
        for p in MIRROR_PREFIXES {
            out.push(format!("{p}{url}"));
        }
    }
    out
}

#[derive(Clone, Debug)]
struct ProbeSample {
    url: String,
    bytes: u64,
    elapsed: Duration,
    total: u64,
    etag: Option<String>,
    last_modified: Option<String>,
    /// 开头那几个探测字节的摘要：用来确认镜像给的是同一个文件。
    digest: [u8; 32],
}

impl ProbeSample {
    fn speed(&self) -> f64 {
        self.bytes as f64 / self.elapsed.as_secs_f64().max(0.001)
    }
}

async fn probe_url(
    client: &reqwest::Client,
    url: &str,
    referer: Option<&str>,
    cookie: Option<&str>,
) -> Option<ProbeSample> {
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + PROBE_TIMEOUT;
    let mut req = client
        .get(url)
        .header(
            reqwest::header::RANGE,
            format!("bytes=0-{}", PROBE_BYTES - 1),
        )
        .header(reqwest::header::ACCEPT, "*/*")
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .header(reqwest::header::USER_AGENT, http::UA);
    if let Some(r) = referer {
        req = req.header(reqwest::header::REFERER, r);
    }
    if let Some(c) = cookie {
        req = req.header(reqwest::header::COOKIE, c);
    }
    let resp = tokio::time::timeout_at(deadline, req.send())
        .await
        .ok()?
        .ok()?;
    if resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        return None;
    }
    let range = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range)?;
    if range.start != 0 || range.total == 0 {
        return None;
    }
    let etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let last_modified = resp
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let want = PROBE_BYTES.min(range.total);
    let mut hasher = Sha256::new();
    let mut bytes = 0u64;
    let mut stream = resp.bytes_stream();
    while bytes < want {
        let next = match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(v) => v,
            Err(_) => break,
        };
        let Some(Ok(chunk)) = next else { break };
        let take = (want - bytes).min(chunk.len() as u64) as usize;
        hasher.update(&chunk[..take]);
        bytes += take as u64;
    }
    // 至少要有 64 KiB（或整个文件），否则可能只是个立刻断流的错误页。
    let min_bytes = (64 * 1024u64).min(range.total);
    if bytes == 0 || bytes < min_bytes {
        return None;
    }
    Some(ProbeSample {
        url: url.to_string(),
        bytes,
        elapsed: started.elapsed(),
        total: range.total,
        etag,
        last_modified,
        digest: hasher.finalize().into(),
    })
}

/// 并发探测所有候选源，收集到截止时间（或全部返回）为止，然后挑最快的。
async fn probe_sources(
    http: &Http,
    spec: &DlSpec,
    expected_total: Option<u64>,
    allow_mirrors: bool,
) -> Option<ProbeSample> {
    let candidates = source_candidates(&spec.url, allow_mirrors && spec.sha256.is_some());
    let official = spec.url.clone();
    let referer = spec.referer.as_deref().map(crate::util::redact_url);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Option<ProbeSample>>();
    for url in &candidates {
        let tx = tx.clone();
        let client = http.download_client().clone();
        let url_owned = url.clone();
        let is_official = url == &official;
        // 登录 Cookie / Referer 只给官方地址；不要把站点的凭据转给第三方镜像。
        let referer = if is_official { referer.clone() } else { None };
        let cookie = if is_official {
            http.cookies_for(url)
        } else {
            None
        };
        tokio::spawn(async move {
            let sample =
                probe_url(&client, &url_owned, referer.as_deref(), cookie.as_deref()).await;
            let _ = tx.send(sample);
        });
    }
    drop(tx);
    let deadline = tokio::time::Instant::now() + PROBE_TIMEOUT + Duration::from_millis(150);
    let mut samples = Vec::new();
    let mut pending = candidates.len();
    while pending > 0 {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(Some(s))) => {
                samples.push(s);
                pending -= 1;
            }
            Ok(Some(None)) => pending -= 1,
            Ok(None) => break,
            Err(_) => break,
        }
    }
    choose_sample(samples, &official, expected_total)
}

/// 从探测结果里挑最快的源。
///
/// * 官方探测成功时，镜像必须和官方同大小、开头字节摘要一致才可用；
/// * 官方与最快的镜像差距在 10% 以内就用官方（少一个中间商）；
/// * 官方探测失败时（被墙/超时），只要镜像符合 `expected_total` 且下载带
///   SHA-256 校验，就允许直接采用镜像。
fn choose_sample(
    samples: Vec<ProbeSample>,
    official: &str,
    expected_total: Option<u64>,
) -> Option<ProbeSample> {
    let official_sample = samples.iter().find(|s| s.url == official).cloned();
    let ref_total = official_sample
        .as_ref()
        .map(|s| s.total)
        .or(expected_total)
        .or_else(|| samples.first().map(|s| s.total))?;
    let official_digest = official_sample.as_ref().map(|s| s.digest);
    let best = samples
        .into_iter()
        .filter(|s| s.total == ref_total)
        .filter(|s| s.url == official || official_digest.is_none_or(|d| d == s.digest))
        .max_by(|a, b| {
            a.speed()
                .partial_cmp(&b.speed())
                .unwrap_or(std::cmp::Ordering::Equal)
        })?;
    if let Some(off) = official_sample.filter(|o| o.speed() * 1.10 >= best.speed()) {
        return Some(off);
    }
    Some(best)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SegmentState {
    /// 闭开区间 `[start, end)`。
    start: u64,
    end: u64,
    /// 分片内已经落盘的字节数。
    done: u64,
}

fn plan_segments(total: u64, conns: usize) -> Vec<SegmentState> {
    let n = conns.max(1) as u64;
    let chunk = total / n;
    if chunk == 0 {
        return vec![SegmentState {
            start: 0,
            end: total,
            done: 0,
        }];
    }
    let mut out = Vec::with_capacity(n as usize);
    let mut start = 0u64;
    for i in 0..n {
        let end = if i + 1 == n { total } else { start + chunk };
        if end > start {
            out.push(SegmentState {
                start,
                end,
                done: 0,
            });
        }
        start = end;
    }
    out
}

fn parallel_conns(total: u64) -> usize {
    const MIB: u64 = 1024 * 1024;
    if total >= 64 * MIB {
        8
    } else if total >= 16 * MIB {
        6
    } else {
        4
    }
}

fn segments_valid(segs: &[SegmentState], total: u64) -> bool {
    let mut cursor = 0u64;
    for s in segs {
        if s.start != cursor || s.end <= s.start || s.done > s.end - s.start {
            return false;
        }
        cursor = s.end;
    }
    cursor == total && !segs.is_empty()
}

fn sum_slots(slots: &[AtomicU64]) -> u64 {
    slots.iter().map(|s| s.load(Ordering::Relaxed)).sum()
}

fn snapshot_segments(segments: &[SegmentState], slots: &[AtomicU64]) -> Vec<SegmentState> {
    segments
        .iter()
        .zip(slots)
        .map(|(s, slot)| SegmentState {
            start: s.start,
            end: s.end,
            done: slot.load(Ordering::Relaxed).min(s.end - s.start),
        })
        .collect()
}

struct WorkerArgs {
    client: reqwest::Client,
    part_path: PathBuf,
    /// 测速胜出的源（可能是镜像）。
    primary: String,
    /// 官方地址：镜像分片失败时，同一个分片改从官方续上。
    fallback: String,
    referer: Option<String>,
    cookie: Option<String>,
    control: Arc<DownloadControl>,
    done: Arc<Vec<AtomicU64>>,
    total: u64,
}

async fn flush_segment(
    file: &mut tokio::fs::File,
    pending: &mut Vec<u8>,
    seg_start: u64,
    done: &mut u64,
    slot: &AtomicU64,
) -> Result<(), String> {
    if pending.is_empty() {
        return Ok(());
    }
    file.seek(std::io::SeekFrom::Start(seg_start + *done))
        .await
        .map_err(|e| format!("写入分片失败: {e}"))?;
    file.write_all(pending)
        .await
        .map_err(|e| format!("写入分片失败: {e}"))?;
    *done += pending.len() as u64;
    pending.clear();
    slot.store(*done, Ordering::Relaxed);
    Ok(())
}

async fn sleep_or_stop(
    stop: &mut tokio::sync::watch::Receiver<bool>,
    control: &DownloadControl,
    duration: Duration,
) -> bool {
    if *stop.borrow() || control.is_canceled() {
        return true;
    }
    tokio::select! {
        biased;
        _ = stop.changed() => true,
        _ = tokio::time::sleep(duration) => false,
    }
}

/// 下载一个分片：从 `seg.start + seg.done` 开始请求 `Range`，按偏移写进 `.part`。
/// 镜像源出错（连接失败 / 非 206 / Content-Range 不对）立即对剩余部分切到官方；
/// 官方也连续失败 `SEGMENT_MAX_FAILS` 次才放弃。
async fn run_segment(
    idx: usize,
    seg: SegmentState,
    a: Arc<WorkerArgs>,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&a.part_path)
        .await
        .map_err(|e| format!("打开分片文件失败: {e}"))?;
    let seg_len = seg.end - seg.start;
    let mut done = seg.done.min(seg_len);
    a.done[idx].store(done, Ordering::Relaxed);
    let mut use_fallback = a.primary == a.fallback;
    let mut failures = 0u32;
    let mut pending: Vec<u8> = Vec::with_capacity(WRITE_BUFFER_SIZE);

    while done < seg_len {
        if *stop.borrow() || a.control.is_canceled() {
            flush_segment(&mut file, &mut pending, seg.start, &mut done, &a.done[idx]).await?;
            return Ok(());
        }
        let start = seg.start + done;
        let end = seg.end - 1;
        let url = if use_fallback {
            a.fallback.as_str()
        } else {
            a.primary.as_str()
        };
        let official = url == a.fallback;
        let mut req = a
            .client
            .get(url)
            .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
            .header(reqwest::header::ACCEPT, "*/*")
            .header(reqwest::header::ACCEPT_ENCODING, "identity")
            .header(reqwest::header::USER_AGENT, http::UA);
        if official {
            if let Some(r) = a.referer.as_deref() {
                req = req.header(reqwest::header::REFERER, r);
            }
            if let Some(c) = a.cookie.as_deref() {
                req = req.header(reqwest::header::COOKIE, c);
            }
        }
        let send = tokio::select! {
            biased;
            _ = stop.changed() => {
                flush_segment(&mut file, &mut pending, seg.start, &mut done, &a.done[idx]).await?;
                return Ok(());
            }
            r = req.send() => r,
        };
        let resp = match send {
            Ok(r) => r,
            Err(e) => {
                let reason = format!("分片 {} 请求失败: {}", idx, http::describe_reqwest(e));
                if !use_fallback && a.primary != a.fallback {
                    use_fallback = true;
                    failures = 0;
                    log::warn!("{reason}，该分片改用官方地址");
                    continue;
                }
                failures += 1;
                if failures >= SEGMENT_MAX_FAILS {
                    return Err(reason);
                }
                if sleep_or_stop(
                    stop,
                    &a.control,
                    Duration::from_millis(400 * failures as u64),
                )
                .await
                {
                    flush_segment(&mut file, &mut pending, seg.start, &mut done, &a.done[idx])
                        .await?;
                    return Ok(());
                }
                continue;
            }
        };
        let status = resp.status();
        let range_ok = status == reqwest::StatusCode::PARTIAL_CONTENT
            && resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
                .is_some_and(|r| r.start == start && r.end == end && r.total == a.total);
        if !range_ok {
            if !use_fallback && a.primary != a.fallback {
                use_fallback = true;
                failures = 0;
                log::warn!(
                    "分片 {} 的源返回 HTTP {}（或 Range 不匹配），改用官方地址",
                    idx,
                    status.as_u16()
                );
                continue;
            }
            failures += 1;
            if failures >= SEGMENT_MAX_FAILS {
                return Err(format!(
                    "分片 {} 返回异常响应 HTTP {}",
                    idx,
                    status.as_u16()
                ));
            }
            if sleep_or_stop(
                stop,
                &a.control,
                Duration::from_millis(400 * failures as u64),
            )
            .await
            {
                flush_segment(&mut file, &mut pending, seg.start, &mut done, &a.done[idx]).await?;
                return Ok(());
            }
            continue;
        }
        failures = 0;
        let before = done;
        let mut stream = resp.bytes_stream();
        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => {
                    flush_segment(&mut file, &mut pending, seg.start, &mut done, &a.done[idx]).await?;
                    return Ok(());
                }
                next = stream.next() => {
                    match next {
                        None => break,
                        Some(Err(e)) => {
                            log::warn!(
                                "分片 {} 传输中断（{}），将续传该分片的剩余部分",
                                idx,
                                http::describe_reqwest(e)
                            );
                            break;
                        }
                        Some(Ok(chunk)) => {
                            pending.extend_from_slice(&chunk);
                            if pending.len() >= WRITE_BUFFER_SIZE {
                                flush_segment(&mut file, &mut pending, seg.start, &mut done, &a.done[idx]).await?;
                            }
                        }
                    }
                }
            }
        }
        flush_segment(&mut file, &mut pending, seg.start, &mut done, &a.done[idx]).await?;
        if done >= seg_len {
            return Ok(());
        }
        if done > before {
            // 这次已经拿到一部分：接着请求剩余部分，不算失败。
            continue;
        }
        // 毫无进展：镜像优先切官方，否则退避重试。
        if !use_fallback && a.primary != a.fallback {
            use_fallback = true;
            failures = 0;
            log::warn!("分片 {} 未取得数据，改用官方地址", idx);
            continue;
        }
        failures += 1;
        if failures >= SEGMENT_MAX_FAILS {
            return Err(format!("分片 {} 下载失败（连接无进展）", idx));
        }
        if sleep_or_stop(
            stop,
            &a.control,
            Duration::from_millis(400 * failures as u64),
        )
        .await
        {
            flush_segment(&mut file, &mut pending, seg.start, &mut done, &a.done[idx]).await?;
            return Ok(());
        }
    }
    Ok(())
}

/// 尝试分片并发下载。
///
/// * `Ok(outcome)`：本次下载已经走完（完成 / 取消 / 失败，断点留着可续）；
/// * `Err(target)`：不适合分片（文件太小、服务器不支持 Range、旧版单流断点），
///   调用方原样走单流循环；此时 `.part` 与元数据都还没动过。
async fn try_parallel<F>(
    http: &Http,
    spec: &DlSpec,
    control: &Arc<DownloadControl>,
    expected: Option<&str>,
    target: Target,
    on_progress: &mut F,
) -> Result<Outcome, Target>
where
    F: FnMut(Progress),
{
    // 分片续传的 .part（meta v2）必须继续走并发；旧版单流断点仍交给单流循环。
    let resuming = target
        .meta
        .as_ref()
        .is_some_and(|m| m.version >= 2 && m.segments.is_some());
    if !resuming {
        if target.resume_len > 0 {
            return Err(target);
        }
        let big_enough =
            is_github_release(&spec.url) || spec.size.is_some_and(|s| s >= PARALLEL_MIN_SIZE);
        if !big_enough || spec.size.is_some_and(|s| s < PARALLEL_MIN_SIZE) {
            return Err(target);
        }
    }
    let expected_total = target.meta.as_ref().and_then(|m| m.total);

    let Some(sample) = probe_sources(http, spec, expected_total, mirrors_enabled()).await else {
        if resuming {
            let downloaded = target
                .meta
                .as_ref()
                .and_then(|m| m.segments.as_ref())
                .map(|segs| segs.iter().map(|s| s.done).sum())
                .unwrap_or(0);
            let total = expected_total.unwrap_or(0);
            return Ok(Outcome::Failed {
                error: "无法连接下载源；已保留断点，可稍后点击「继续」".into(),
                downloaded,
                total,
            });
        }
        return Err(target);
    };
    let total = sample.total;
    if control.is_canceled() {
        // 测速期间用户点了暂停/取消：没动过 .part（新任务）或保留原断点（续传）。
        if resuming {
            let downloaded = target
                .meta
                .as_ref()
                .and_then(|m| m.segments.as_ref())
                .map(|segs| segs.iter().map(|s| s.done).sum())
                .unwrap_or(0);
            return Ok(Outcome::Canceled {
                paused: control.is_paused(),
                downloaded,
                total: expected_total.unwrap_or(total),
            });
        }
        return Err(target);
    }
    if total < PARALLEL_MIN_SIZE {
        if resuming {
            // 远端文件变小了，原来的分片布局没有意义；丢掉旧断点，让调用方重来。
            let _ = tokio::fs::remove_file(part_meta_path(&target.part_path)).await;
            if let Err(e) = target.file.set_len(0).await {
                return Ok(Outcome::Failed {
                    error: format!("重置断点失败: {e}"),
                    downloaded: 0,
                    total,
                });
            }
        }
        return Err(target);
    }

    let Target {
        final_path,
        part_path,
        file,
        resume_len: _,
        meta,
        guard: _guard,
    } = target;
    // 分片 worker 各自开句柄按偏移写；这里先关掉占位句柄，Windows 上发布重命名才不会被挡。
    drop(file);

    let mut segments = if resuming {
        meta.as_ref()
            .and_then(|m| m.segments.clone())
            .filter(|segs| expected_total == Some(total) && segments_valid(segs, total))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if segments.is_empty() {
        segments = plan_segments(total, parallel_conns(total));
        // 远端文件变了或旧内容不可用：从头写。
        match tokio::fs::OpenOptions::new()
            .write(true)
            .open(&part_path)
            .await
        {
            Ok(f) => {
                if let Err(e) = f.set_len(0).await {
                    return Ok(Outcome::Failed {
                        error: format!("重置分片文件失败: {e}"),
                        downloaded: 0,
                        total,
                    });
                }
            }
            Err(e) => {
                return Ok(Outcome::Failed {
                    error: format!("打开分片文件失败: {e}"),
                    downloaded: 0,
                    total,
                })
            }
        }
    }
    // 预分配最终大小：分片按偏移写，不依赖写入顺序。
    match tokio::fs::OpenOptions::new()
        .write(true)
        .open(&part_path)
        .await
    {
        Ok(f) => {
            if let Err(e) = f.set_len(total).await {
                return Ok(Outcome::Failed {
                    error: format!("预分配下载文件失败: {e}"),
                    downloaded: segments.iter().map(|s| s.done).sum(),
                    total,
                });
            }
        }
        Err(e) => {
            return Ok(Outcome::Failed {
                error: format!("打开分片文件失败: {e}"),
                downloaded: segments.iter().map(|s| s.done).sum(),
                total,
            })
        }
    }

    let next_meta = PartMeta {
        version: 2,
        url_hash: hash_url(&spec.url),
        sha256: expected.map(|s| s.to_string()),
        etag: sample.etag.clone(),
        last_modified: sample.last_modified.clone(),
        total: Some(total),
        segments: Some(segments.clone()),
    };
    if let Err(e) = write_part_meta(&part_path, &next_meta).await {
        return Ok(Outcome::Failed {
            error: format!("写入断点元数据失败: {e}"),
            downloaded: segments.iter().map(|s| s.done).sum(),
            total,
        });
    }

    log::info!(
        "分片下载 {}：{} 个连接，源 {}（{}）",
        spec.file,
        segments.len(),
        if sample.url == spec.url {
            "官方"
        } else {
            "镜像"
        },
        if sample.url == spec.url {
            "—".to_string()
        } else {
            crate::util::redact_url(&sample.url)
        }
    );

    let done_slots: Arc<Vec<AtomicU64>> =
        Arc::new(segments.iter().map(|s| AtomicU64::new(s.done)).collect());
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let args = Arc::new(WorkerArgs {
        client: http.download_client().clone(),
        part_path: part_path.clone(),
        primary: sample.url.clone(),
        fallback: spec.url.clone(),
        referer: spec.referer.as_deref().map(crate::util::redact_url),
        cookie: http.cookies_for(&spec.url),
        control: control.clone(),
        done: done_slots.clone(),
        total,
    });
    let mut set = tokio::task::JoinSet::new();
    for (idx, seg) in segments.iter().enumerate() {
        let a = args.clone();
        let seg = seg.clone();
        let mut stop = stop_rx.clone();
        set.spawn(async move { run_segment(idx, seg, a, &mut stop).await });
    }
    drop(stop_rx);
    drop(args);

    let mut speed = 0f64;
    let mut win_start = Instant::now();
    let mut win_base = 0u64;
    let mut last_emit = Instant::now();
    let mut last_meta = Instant::now();
    on_progress(Progress {
        downloaded: sum_slots(&done_slots),
        total,
        speed: 0.0,
    });

    loop {
        tokio::select! {
            biased;
            _ = control.changed.notified() => {
                if control.is_canceled() {
                    let _ = stop_tx.send(true);
                    while set.join_next().await.is_some() {}
                    let downloaded = sum_slots(&done_slots);
                    let mut m = next_meta.clone();
                    m.segments = Some(snapshot_segments(&segments, &done_slots));
                    let _ = write_part_meta(&part_path, &m).await;
                    return Ok(Outcome::Canceled {
                        paused: control.is_paused(),
                        downloaded,
                        total,
                    });
                }
            }
            joined = set.join_next() => {
                let mut failure: Option<String> = None;
                match joined {
                    None => break,
                    Some(Ok(Ok(()))) => {}
                    Some(Ok(Err(e))) => failure = Some(e),
                    Some(Err(e)) => failure = Some(format!("分片任务异常: {e}")),
                }
                if let Some(error) = failure {
                    let _ = stop_tx.send(true);
                    while set.join_next().await.is_some() {}
                    let downloaded = sum_slots(&done_slots);
                    let mut m = next_meta.clone();
                    m.segments = Some(snapshot_segments(&segments, &done_slots));
                    let _ = write_part_meta(&part_path, &m).await;
                    return Ok(Outcome::Failed {
                        error: format!(
                            "{error}；已下载 {}，可点击「继续」断点续传",
                            crate::util::fmt_bytes(downloaded)
                        ),
                        downloaded,
                        total,
                    });
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(140)) => {
                let now = Instant::now();
                let downloaded = sum_slots(&done_slots);
                let window = now.duration_since(win_start);
                if window >= Duration::from_millis(500) {
                    speed = downloaded.saturating_sub(win_base) as f64 / window.as_secs_f64();
                    win_start = now;
                    win_base = downloaded;
                }
                if last_emit.elapsed() >= Duration::from_millis(140) {
                    last_emit = now;
                    on_progress(Progress { downloaded, total, speed });
                }
                if last_meta.elapsed() >= Duration::from_secs(1) {
                    last_meta = now;
                    let mut m = next_meta.clone();
                    m.segments = Some(snapshot_segments(&segments, &done_slots));
                    let _ = write_part_meta(&part_path, &m).await;
                }
            }
        }
    }

    let downloaded = sum_slots(&done_slots);
    let complete = segments
        .iter()
        .enumerate()
        .all(|(i, s)| done_slots[i].load(Ordering::Relaxed) >= s.end - s.start);
    if !complete || downloaded != total {
        let mut m = next_meta.clone();
        m.segments = Some(snapshot_segments(&segments, &done_slots));
        let _ = write_part_meta(&part_path, &m).await;
        return Ok(Outcome::Failed {
            error: "分片下载未全部完成；已保留断点，可点击「继续」".into(),
            downloaded,
            total,
        });
    }
    match tokio::fs::OpenOptions::new()
        .write(true)
        .open(&part_path)
        .await
    {
        Ok(f) => {
            if let Err(e) = f.sync_all().await {
                return Ok(Outcome::Failed {
                    error: format!("写入磁盘失败: {e}"),
                    downloaded,
                    total,
                });
            }
        }
        Err(e) => {
            return Ok(Outcome::Failed {
                error: format!("打开下载文件失败: {e}"),
                downloaded,
                total,
            })
        }
    }

    let mut sha_ok = None;
    let mut sha_actual = None;
    if let Some(exp) = expected {
        let p = part_path.clone();
        let hashed = tokio::task::spawn_blocking(move || sha256_prefix(&p, total)).await;
        match hashed {
            Ok(Ok(h)) => {
                let actual = hex::encode(h.finalize());
                if !actual.eq_ignore_ascii_case(exp) {
                    let _ = tokio::fs::remove_file(&part_path).await;
                    let _ = tokio::fs::remove_file(part_meta_path(&part_path)).await;
                    return Ok(Outcome::Failed {
                        error: "SHA-256 校验失败，文件已删除（可能被截断或篡改）".into(),
                        downloaded,
                        total,
                    });
                }
                sha_ok = Some(true);
                sha_actual = Some(actual);
            }
            Ok(Err(e)) => {
                return Ok(Outcome::Failed {
                    error: format!("SHA-256 校验失败：无法读取下载文件（{e}）"),
                    downloaded,
                    total,
                })
            }
            Err(e) => {
                return Ok(Outcome::Failed {
                    error: format!("SHA-256 校验任务异常: {e}"),
                    downloaded,
                    total,
                })
            }
        }
    }

    let published = match publish_no_replace(&part_path, &final_path).await {
        Ok(p) => p,
        Err(e) => {
            return Ok(Outcome::Failed {
                error: format!("发布下载文件失败: {e}"),
                downloaded,
                total,
            })
        }
    };
    let _ = tokio::fs::remove_file(part_meta_path(&part_path)).await;
    log::info!(
        "分片下载完成 {}（{}），SHA-256 {}",
        spec.file,
        crate::util::fmt_bytes(downloaded),
        match sha_ok {
            Some(true) => "通过",
            Some(false) => "不匹配",
            None => "未提供",
        }
    );
    Ok(Outcome::Done {
        path: published.to_string_lossy().to_string(),
        size: downloaded,
        sha_ok,
        sha_actual,
    })
}

fn canceled_outcome(control: &DownloadControl, downloaded: u64, total: u64) -> Outcome {
    Outcome::Canceled {
        paused: control.is_paused(),
        downloaded,
        total,
    }
}

fn write_error(e: std::io::Error, downloaded: u64, total: u64) -> Outcome {
    Outcome::Failed {
        error: format!("写入失败: {e}"),
        downloaded,
        total,
    }
}

async fn wait_or_cancel(control: &Arc<DownloadControl>, duration: Duration) -> bool {
    if control.is_canceled() {
        return true;
    }
    tokio::select! {
        biased;
        _ = control.changed.notified() => true,
        _ = tokio::time::sleep(duration) => false,
    }
}

#[derive(Clone, Copy, Debug)]
struct ContentRange {
    start: u64,
    end: u64,
    total: u64,
}

fn parse_content_range(value: &str) -> Option<ContentRange> {
    let (unit, rest) = value.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse().ok()?;
    let end = end.parse().ok()?;
    let total = total.parse().ok()?;
    if end < start || total <= end {
        return None;
    }
    Some(ContentRange { start, end, total })
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn sha256_prefix(path: &Path, len: u64) -> std::io::Result<Sha256> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut remaining = len;
    let mut buf = vec![0u8; 128 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "断点文件比元数据记录的短",
            ));
        }
        hasher.update(&buf[..n]);
        remaining -= n as u64;
    }
    Ok(hasher)
}

async fn publish_no_replace(part_path: &Path, final_path: &Path) -> std::io::Result<PathBuf> {
    let file_name = final_path
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "目标文件名无效"))?;
    let (stem, ext) = split_ext(&sanitize(&file_name.to_string_lossy()));
    for i in 0..999u32 {
        let candidate = if i == 0 {
            final_path.to_path_buf()
        } else {
            final_path.with_file_name(format!("{stem} ({i}){ext}"))
        };
        match tokio::fs::hard_link(part_path, &candidate).await {
            Ok(()) => {
                if let Err(e) = tokio::fs::remove_file(part_path).await {
                    log::warn!("下载已发布，但清理 .part 失败: {e}");
                }
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "目标文件重名过多",
    ))
}

/// Write and account for a whole batch. If the disk fails mid-write, keep the
/// unwritten suffix in `pending` and count only bytes that actually reached the
/// file, so a later resume cannot skip data.
async fn flush_write_buffer<W>(
    writer: &mut W,
    pending: &mut Vec<u8>,
    downloaded: &mut u64,
    mut hasher: Option<&mut Sha256>,
) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut offset = 0;
    while offset < pending.len() {
        match writer.write(&pending[offset..]).await {
            Ok(0) => {
                pending.drain(..offset);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "写入下载文件时返回 0 字节",
                ));
            }
            Ok(n) => {
                offset += n;
                *downloaded += n as u64;
                if let Some(h) = hasher.as_deref_mut() {
                    h.update(&pending[offset - n..offset]);
                }
            }
            Err(e) => {
                pending.drain(..offset);
                return Err(e);
            }
        }
    }
    pending.clear();
    Ok(())
}

/// Identity and validators for a resumable `.part`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PartMeta {
    version: u8,
    /// Hash of the exact URL. Signed URLs often carry credentials in the query;
    /// the sidecar must not persist the URL itself.
    url_hash: String,
    sha256: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
    total: Option<u64>,
    /// v2 起：分片下载每片的进度（v1 单流断点没有这个字段）。
    #[serde(default)]
    segments: Option<Vec<SegmentState>>,
}

fn part_meta_path(part_path: &Path) -> PathBuf {
    let mut name = part_path.as_os_str().to_os_string();
    name.push(".meta.json");
    PathBuf::from(name)
}

fn hash_url(url: &str) -> String {
    hex::encode(Sha256::digest(url.as_bytes()))
}

async fn read_part_meta(part_path: &Path) -> Option<PartMeta> {
    let text = tokio::fs::read_to_string(part_meta_path(part_path))
        .await
        .ok()?;
    serde_json::from_str(&text).ok()
}

async fn write_part_meta(part_path: &Path, meta: &PartMeta) -> std::io::Result<()> {
    let text = serde_json::to_vec(meta)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    tokio::fs::write(part_meta_path(part_path), text).await
}

/// A reserved download destination. The file stays open and locked for the whole
/// worker, so another process cannot resume the same `.part` concurrently.
struct Target {
    final_path: PathBuf,
    part_path: PathBuf,
    file: tokio::fs::File,
    resume_len: u64,
    meta: Option<PartMeta>,
    guard: PartGuard,
}

/// `.part` paths currently owned by a running task.
fn active_parts() -> &'static Mutex<HashSet<PathBuf>> {
    static ACTIVE: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

struct PartGuard {
    part: PathBuf,
    _lock: std::fs::File,
}

impl PartGuard {
    fn claim(path: &Path) -> Option<Self> {
        let mut set = active_parts().lock().ok()?;
        if !set.insert(path.to_path_buf()) {
            return None;
        }
        drop(set);

        let mut lock_name = path.as_os_str().to_os_string();
        lock_name.push(".lock");
        let lock = match std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(PathBuf::from(lock_name))
        {
            Ok(f) => f,
            Err(_) => {
                if let Ok(mut set) = active_parts().lock() {
                    set.remove(path);
                }
                return None;
            }
        };
        if lock.try_lock_exclusive().is_err() {
            if let Ok(mut set) = active_parts().lock() {
                set.remove(path);
            }
            return None;
        }
        Some(Self {
            part: path.to_path_buf(),
            _lock: lock,
        })
    }
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = active_parts().lock() {
            set.remove(&self.part);
        }
    }
}

/// Pick a free filename and reserve its `.part` atomically. Existing partials
/// are resumed only when their sidecar proves they belong to this exact URL and
/// expected digest; otherwise they are safely restarted.
async fn claim_target(
    dir: &Path,
    file: &str,
    url: &str,
    sha256: Option<&str>,
) -> std::io::Result<Target> {
    let safe = sanitize(file);
    let (stem, ext) = split_ext(&safe);
    for i in 0..999u32 {
        let name = if i == 0 {
            safe.clone()
        } else {
            format!("{stem} ({i}){ext}")
        };
        let final_path = dir.join(&name);
        if final_path.exists() {
            continue;
        }
        let part_path = dir.join(format!("{name}.part"));
        let Some(guard) = PartGuard::claim(&part_path) else {
            continue;
        };
        let opened = open_part(&part_path, url, sha256).await?;
        return Ok(Target {
            final_path,
            part_path,
            file: opened.0,
            resume_len: opened.1,
            meta: opened.2,
            guard,
        });
    }
    // 999 collisions: fall back to a timestamped name.
    let name = format!("{stem}-{}{ext}", crate::util::now_secs());
    let final_path = dir.join(&name);
    let part_path = dir.join(format!("{name}.part"));
    let guard = PartGuard::claim(&part_path).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::AlreadyExists, "同名下载正在进行中")
    })?;
    let (file, resume_len, meta) = open_part(&part_path, url, sha256).await?;
    Ok(Target {
        final_path,
        part_path,
        file,
        resume_len,
        meta,
        guard,
    })
}

async fn open_part(
    part_path: &Path,
    url: &str,
    sha256: Option<&str>,
) -> std::io::Result<(tokio::fs::File, u64, Option<PartMeta>)> {
    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(part_path)
        .await?;
    let len = file.metadata().await?.len();
    let meta = read_part_meta(part_path).await;
    let valid = meta.as_ref().is_some_and(|m| match m.version {
        1 => {
            m.url_hash == hash_url(url)
                && m.sha256.as_deref() == sha256
                && m.total.is_none_or(|total| len <= total)
        }
        2 => {
            m.url_hash == hash_url(url)
                && m.sha256.as_deref() == sha256
                && m.total.is_some_and(|total| {
                    len <= total
                        && m.segments
                            .as_deref()
                            .is_some_and(|segs| segments_valid(segs, total))
                })
        }
        _ => false,
    });
    if valid {
        // v2（分片）的进度在 segments 里，不走单流的前缀续传语义。
        let resume = if meta.as_ref().is_some_and(|m| m.version >= 2) {
            0
        } else {
            len
        };
        return Ok((file, resume, meta));
    }

    // No trustworthy identity for this partial: restart rather than append
    // bytes from a different URL/version to it.
    file.set_len(0).await?;
    file.seek(std::io::SeekFrom::Start(0)).await?;
    let _ = tokio::fs::remove_file(part_meta_path(part_path)).await;
    Ok((file, 0, None))
}

fn split_ext(name: &str) -> (String, String) {
    if let Some(pos) = name.rfind('.') {
        if pos > 0 && name.len() - pos <= 12 {
            return (name[..pos].to_string(), name[pos..].to_string());
        }
    }
    (name.to_string(), String::new())
}

pub fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() {
        return "download.bin".into();
    }
    let cleaned = if cleaned.chars().count() > 180 {
        cleaned.chars().take(180).collect::<String>()
    } else {
        cleaned
    };
    // Windows device names are still special even with an extension: `NUL.exe`
    // opens the device, not a file. Prefix instead of dropping the name.
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = cleaned.split('.').next().unwrap_or("").to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        return format!("_{cleaned}");
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes() {
        assert_eq!(sanitize("a/b:c?.zip"), "a_b_c_.zip");
        assert_eq!(sanitize("   "), "download.bin");
    }

    #[test]
    fn escapes_windows_device_names() {
        assert_eq!(sanitize("NUL.exe"), "_NUL.exe");
        assert_eq!(sanitize("con"), "_con");
        // A name that merely starts with a device name is fine.
        assert_eq!(sanitize("console.zip"), "console.zip");
    }

    #[test]
    fn parses_content_ranges_strictly() {
        let range = parse_content_range("bytes 10-19/20").unwrap();
        assert_eq!((range.start, range.end, range.total), (10, 19, 20));
        assert!(parse_content_range("items 0-9/10").is_none());
        assert!(parse_content_range("bytes 9-8/10").is_none());
        assert!(parse_content_range("bytes 0-10/10").is_none());
        assert!(parse_content_range("bytes 0-9/*").is_none());
    }

    // ---- 大文件：断流自动续传 / 无进展及时放弃 ----

    /// 极简 HTTP 服务：`cut` 表示"这次只发这么多字节就断开"，`honor_range` 决定是否支持 Range。
    fn spawn_server(
        body: Vec<u8>,
        cut: Option<usize>,
        honor_range: bool,
    ) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let range = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .and_then(|l| l.split('=').nth(1))
                    .and_then(|v| v.split('-').next())
                    .and_then(|v| v.trim().parse::<usize>().ok());
                let start = if honor_range { range.unwrap_or(0) } else { 0 };
                let rest = &body[start.min(body.len())..];
                let send = match cut {
                    Some(c) => &rest[..c.min(rest.len())],
                    None => rest,
                };
                let head = if start > 0 {
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        start,
                        body.len().saturating_sub(1),
                        body.len(),
                        rest.len()
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        rest.len()
                    )
                };
                let _ = s.write_all(head.as_bytes());
                let _ = s.write_all(send);
                let _ = s.flush();
                // 提前关闭连接：模拟对端中途断开 / 读超时。
            }
        });
        (format!("http://{addr}/big.bin"), handle)
    }

    fn spawn_raw_response(response: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut req = [0u8; 4096];
            let _ = s.read(&mut req);
            let _ = s.write_all(&response);
            let _ = s.flush();
        });
        (format!("http://{addr}/big.bin"), handle)
    }

    fn spec_for(url: &str, dir: &Path) -> DlSpec {
        DlSpec {
            id: "t".into(),
            track_id: "t".into(),
            app: "big".into(),
            version: "1".into(),
            file: "big.bin".into(),
            url: url.to_string(),
            dir: dir.to_path_buf(),
            sha256: None,
            size: None,
            referer: None,
        }
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "app-monitor-{tag}-{}-{}",
            std::process::id(),
            crate::util::now_secs()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// 第一次只给 40% 就断线，第二次带着 Range 拿下剩余部分 —— 中间不该报失败。
    #[tokio::test]
    async fn resumes_after_connection_drops() {
        // More than one 256 KiB batch, with a partial batch left over at the
        // disconnect. The resume offset must include that flushed tail exactly.
        let body: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
        let cut_at = 400_000;
        let (url, _h) = spawn_server(body.clone(), Some(cut_at), true);
        let dir = tmpdir("resume");
        let http = Http::new("", None).unwrap();
        let mut spec = spec_for(&url, &dir);
        spec.sha256 = Some(hex::encode(Sha256::digest(&body)));

        let outcome = run(&http, &spec, Arc::new(DownloadControl::default()), |_p| {}).await;

        match outcome {
            Outcome::Done {
                size, path, sha_ok, ..
            } => {
                assert_eq!(size, body.len() as u64, "续传后大小不对");
                let got = std::fs::read(&path).unwrap();
                assert_eq!(got, body, "续传拼出来的内容不对");
                assert_eq!(sha_ok, Some(true), "续传后的增量 SHA-256 应通过");
            }
            other => panic!("应当自动续传成功，实际 {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 取消时，不足一批的网络数据也必须落盘；否则 `.part` 比界面显示的短，
    /// 下次继续会从错误偏移重下。
    #[tokio::test]
    async fn cancel_flushes_pending_tail() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        let first: Vec<u8> = (0..100_000u32).map(|i| (i % 239) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let release_tail = Arc::new(AtomicBool::new(false));
        let server_release = release_tail.clone();
        let server_first = first.clone();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut req = [0u8; 4096];
            let _ = s.read(&mut req);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_first.len() + 1
            );
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(&server_first[..50_000]);
            let _ = s.flush();
            // Force a progress emission while the download loop is live.
            std::thread::sleep(Duration::from_millis(180));
            let _ = s.write_all(&server_first[50_000..]);
            let _ = s.flush();
            while !server_release.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = s.write_all(&[0xA5]);
            let _ = s.flush();
        });

        let dir = tmpdir("cancel-tail");
        let http = Arc::new(Http::new("", None).unwrap());
        let spec = spec_for(&format!("http://{addr}/big.bin"), &dir);
        let control = Arc::new(DownloadControl::default());
        let task_control = control.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut task = tokio::spawn(async move {
            run(&http, &spec, task_control, move |p| {
                let _ = tx.send(p.downloaded);
            })
            .await
        });

        let saw_pending = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(downloaded) = rx.recv().await {
                if downloaded >= first.len() as u64 {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        control.cancel_now();
        let outcome = tokio::time::timeout(Duration::from_millis(500), &mut task).await;
        release_tail.store(true, Ordering::Relaxed);
        let outcome = outcome.expect("取消应立即唤醒阻塞中的下载 worker").unwrap();
        server.join().unwrap();

        assert!(saw_pending, "取消前没有观察到已接收的尾部数据");
        match outcome {
            Outcome::Canceled { downloaded, .. } => assert_eq!(downloaded, first.len() as u64),
            other => panic!("应当取消成功，实际 {other:?}"),
        }
        assert_eq!(std::fs::read(dir.join("big.bin.part")).unwrap(), first);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A failed disk write must not count bytes that never reached the file as
    /// downloaded; otherwise the next `Range` would skip part of the response.
    #[tokio::test]
    async fn failed_write_keeps_resume_offset() {
        use std::io;
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct FailAfter {
            accepted: Vec<u8>,
            remaining: usize,
        }

        impl AsyncWrite for FailAfter {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if self.remaining == 0 {
                    return Poll::Ready(Err(io::Error::other("disk full")));
                }
                let n = buf.len().min(self.remaining);
                self.accepted.extend_from_slice(&buf[..n]);
                self.remaining -= n;
                Poll::Ready(Ok(n))
            }

            fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let mut writer = FailAfter {
            accepted: Vec::new(),
            remaining: 2,
        };
        let mut pending = b"abcdef".to_vec();
        let mut downloaded = 3u64;

        let err = flush_write_buffer(&mut writer, &mut pending, &mut downloaded, None)
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "disk full");
        assert_eq!(writer.accepted, b"ab");
        assert_eq!(downloaded, 5, "只应计入真正写出去的 2 字节");
        assert_eq!(pending, b"cdef", "未写出的后缀必须留在缓冲区里");
    }

    #[tokio::test]
    async fn rejects_non_file_success_status() {
        let dir = tmpdir("no-content");
        let (url, _h) = spawn_raw_response(
            b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        );
        let http = Http::new("", None).unwrap();
        let spec = spec_for(&url, &dir);
        let outcome = run(&http, &spec, Arc::new(DownloadControl::default()), |_p| {}).await;
        assert!(matches!(outcome, Outcome::Failed { error, .. } if error.contains("204")));
        assert!(!dir.join("big.bin").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rejects_mismatched_content_range_start() {
        let dir = tmpdir("bad-range");
        let (url, _h) = spawn_raw_response(
            b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9/20\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789"
                .to_vec(),
        );
        let first = claim_target(&dir, "big.bin", &url, None).await.unwrap();
        first.file.set_len(10).await.unwrap();
        write_part_meta(
            &first.part_path,
            &PartMeta {
                version: 1,
                url_hash: hash_url(&url),
                sha256: None,
                etag: None,
                last_modified: None,
                total: Some(20),
                segments: None,
            },
        )
        .await
        .unwrap();
        drop(first);

        let http = Http::new("", None).unwrap();
        let spec = spec_for(&url, &dir);
        let outcome = run(&http, &spec, Arc::new(DownloadControl::default()), |_p| {}).await;
        assert!(
            matches!(outcome, Outcome::Failed { error, .. } if error.contains("断点偏移不一致"))
        );
        assert_eq!(std::fs::read(dir.join("big.bin.part")).unwrap().len(), 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rejects_content_encoding() {
        let dir = tmpdir("encoded");
        let (url, _h) = spawn_raw_response(
            b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc"
                .to_vec(),
        );
        let http = Http::new("", None).unwrap();
        let spec = spec_for(&url, &dir);
        let outcome = run(&http, &spec, Arc::new(DownloadControl::default()), |_p| {}).await;
        assert!(matches!(outcome, Outcome::Failed { error, .. } if error.contains("压缩编码")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn part_identity_mismatch_restarts() {
        let dir = tmpdir("identity");
        let first = claim_target(&dir, "big.bin", "https://example.test/a.zip", None)
            .await
            .unwrap();
        first.file.set_len(7).await.unwrap();
        write_part_meta(
            &first.part_path,
            &PartMeta {
                version: 1,
                url_hash: hash_url("https://example.test/a.zip"),
                sha256: None,
                etag: None,
                last_modified: None,
                total: Some(100),
                segments: None,
            },
        )
        .await
        .unwrap();
        let sidecar = std::fs::read_to_string(part_meta_path(&first.part_path)).unwrap();
        assert!(
            !sidecar.contains("example.test"),
            "断点元数据不应保存原始签名 URL"
        );
        drop(first);

        let second = claim_target(&dir, "big.bin", "https://example.test/b.zip", None)
            .await
            .unwrap();
        assert_eq!(second.resume_len, 0);
        assert_eq!(second.file.metadata().await.unwrap().len(), 0);
        drop(second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn publish_never_overwrites_existing_file() {
        let dir = tmpdir("publish");
        let part = dir.join("big.bin.part");
        let final_path = dir.join("big.bin");
        tokio::fs::write(&part, b"new").await.unwrap();
        tokio::fs::write(&final_path, b"old").await.unwrap();

        let published = publish_no_replace(&part, &final_path).await.unwrap();
        assert_ne!(published, final_path);
        assert_eq!(tokio::fs::read(&final_path).await.unwrap(), b"old");
        assert_eq!(tokio::fs::read(&published).await.unwrap(), b"new");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 每次都一点不给就断线 → 三轮之后放弃，而不是无限重试。
    #[tokio::test]
    async fn gives_up_when_no_progress() {
        let body = vec![7u8; 200_000];
        let (url, _h) = spawn_server(body.clone(), Some(0), true);
        let dir = tmpdir("stall");
        let http = Http::new("", None).unwrap();
        let spec = spec_for(&url, &dir);

        let outcome = run(&http, &spec, Arc::new(DownloadControl::default()), |_p| {}).await;

        match outcome {
            Outcome::Failed { error, .. } => {
                assert!(
                    error.contains("可点击「继续」"),
                    "错误缺少续传提示: {error}"
                );
            }
            other => panic!("应当失败，实际 {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two downloads that resolve to the same filename must not share a `.part`.
    #[tokio::test]
    async fn concurrent_claims_get_distinct_paths() {
        let dir = std::env::temp_dir().join(format!(
            "app-monitor-claim-{}-{}",
            std::process::id(),
            crate::util::now_secs()
        ));
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let first = claim_target(&dir, "same.zip", "https://example.test/same.zip", None)
            .await
            .unwrap();
        let second = claim_target(&dir, "same.zip", "https://example.test/same.zip", None)
            .await
            .unwrap();
        assert_ne!(first.part_path, second.part_path);
        assert_ne!(first.final_path, second.final_path);
        assert!(first.part_path.exists() && second.part_path.exists());

        drop(first);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    // ---- 分片并发 / 下载源测速 ----

    #[test]
    fn candidates_only_mirror_github_release_assets() {
        let gh = "https://github.com/o/r/releases/download/v1/app.zip";
        assert!(is_github_release(gh));
        assert!(!is_github_release("https://github.com/o/r"));
        assert!(!is_github_release(
            "https://example.com/o/r/releases/download/v1/app.zip"
        ));
        let all = source_candidates(gh, true);
        assert_eq!(all[0], gh);
        assert_eq!(all.len(), 1 + MIRROR_PREFIXES.len());
        assert_eq!(all[1], format!("https://gh-proxy.org/{gh}"));
        // 关闭镜像（或没有 SHA-256 可校验）时只留官方源。
        assert_eq!(source_candidates(gh, false), vec![gh.to_string()]);
        let other = "https://d.example.com/app.zip";
        assert_eq!(source_candidates(other, true), vec![other.to_string()]);
    }

    #[test]
    fn plans_segments_cover_the_whole_file() {
        let total = 10 * 1024 * 1024 + 3;
        let segs = plan_segments(total, 4);
        assert_eq!(segs.len(), 4);
        assert!(segments_valid(&segs, total));
        assert_eq!(segs[0].start, 0);
        assert_eq!(segs[3].end, total);
        assert!(segs.iter().all(|s| s.done == 0));
        // 分片不重叠、不留缝
        for pair in segs.windows(2) {
            assert_eq!(pair[0].end, pair[1].start);
        }
        assert!(!segments_valid(&segs, total - 1));
        assert!(plan_segments(3, 4).len() <= 4);
        assert_eq!(parallel_conns(4 << 20), 4);
        assert_eq!(parallel_conns(20 << 20), 6);
        assert_eq!(parallel_conns(100 << 20), 8);
    }

    fn sample(url: &str, bytes: u64, ms: u64, total: u64, digest: u8) -> ProbeSample {
        ProbeSample {
            url: url.to_string(),
            bytes,
            elapsed: Duration::from_millis(ms),
            total,
            etag: None,
            last_modified: None,
            digest: [digest; 32],
        }
    }

    #[test]
    fn picks_fastest_valid_source_and_prefers_official_on_ties() {
        let official = "https://github.com/o/r/releases/download/v1/app.zip";
        let mirror = format!("https://gh-proxy.org/{official}");
        let slow_mirror = format!("https://gh-proxy.com/{official}");
        let total = 10_000_000;

        // 镜像明显更快 → 选镜像
        let got = choose_sample(
            vec![
                sample(official, 100_000, 1000, total, 1),
                sample(&mirror, 300_000, 1000, total, 1),
                sample(&slow_mirror, 50_000, 1000, total, 1),
            ],
            official,
            None,
        )
        .unwrap();
        assert_eq!(got.url, mirror);

        // 官方与最快镜像差距在 10% 以内 → 用官方
        let got = choose_sample(
            vec![
                sample(official, 100_000, 1000, total, 1),
                sample(&mirror, 105_000, 1000, total, 1),
            ],
            official,
            None,
        )
        .unwrap();
        assert_eq!(got.url, official);

        // 镜像开头内容与官方不同（摘要不一致）→ 不采用
        let got = choose_sample(
            vec![
                sample(official, 100_000, 1000, total, 1),
                sample(&mirror, 300_000, 1000, total, 2),
            ],
            official,
            None,
        )
        .unwrap();
        assert_eq!(got.url, official);

        // 文件大小不一致 → 不采用
        let got = choose_sample(
            vec![
                sample(official, 100_000, 1000, total, 1),
                sample(&mirror, 300_000, 1000, total + 1, 1),
            ],
            official,
            None,
        )
        .unwrap();
        assert_eq!(got.url, official);

        // 官方连不上（无样本）：带摘要的下载可以直接用镜像
        let got = choose_sample(
            vec![sample(&mirror, 300_000, 1000, total, 1)],
            official,
            None,
        )
        .unwrap();
        assert_eq!(got.url, mirror);
        // 但和预期的总大小对不上就不行（续传时不能换文件）
        assert!(choose_sample(
            vec![sample(&mirror, 300_000, 1000, total, 1)],
            official,
            Some(total + 1)
        )
        .is_none());
    }

    /// 多连接 + Range 的本地服务：每个连接一个线程，按 `Range: bytes=a-b` 回 206。
    fn spawn_parallel_server(
        body: Vec<u8>,
        log: Arc<Mutex<Vec<(u64, u64)>>>,
    ) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let body = body.clone();
                let log = log.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 8192];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let range = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split('=').nth(1))
                        .and_then(|v| {
                            let (a, b) = v.split_once('-')?;
                            Some((a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?))
                        });
                    let (start, end) = match range {
                        Some((a, b)) => (
                            a as usize,
                            b.min(body.len().saturating_sub(1) as u64) as usize,
                        ),
                        None => (0, body.len().saturating_sub(1)),
                    };
                    if start > end || start >= body.len() {
                        let _ = s.write_all(
                            b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        return;
                    }
                    log.lock().unwrap().push((start as u64, end as u64));
                    let slice = &body[start..=end];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        start,
                        end,
                        body.len(),
                        slice.len()
                    );
                    let _ = s.write_all(head.as_bytes());
                    let _ = s.write_all(slice);
                    let _ = s.flush();
                });
            }
        });
        (format!("http://{addr}/big.bin"), handle)
    }

    /// 发一点数据后挂住连接，等测试放行才关；用来在分片下载中途暂停。
    fn spawn_gated_server(
        body: Vec<u8>,
        release: Arc<AtomicBool>,
    ) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let body = body.clone();
                let release = release.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 8192];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let range = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split('=').nth(1))
                        .and_then(|v| {
                            let (a, b) = v.split_once('-')?;
                            Some((a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?))
                        });
                    let (start, end) = match range {
                        Some((a, b)) => (
                            a as usize,
                            b.min(body.len().saturating_sub(1) as u64) as usize,
                        ),
                        None => (0, body.len().saturating_sub(1)),
                    };
                    if start > end || start >= body.len() {
                        return;
                    }
                    let slice = &body[start..=end];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        start, end, body.len(), slice.len()
                    );
                    let _ = s.write_all(head.as_bytes());
                    // 测速探测必须完整返回，否则根本不会进入分片下载。
                    if slice.len() <= PROBE_BYTES as usize {
                        let _ = s.write_all(slice);
                        let _ = s.flush();
                        return;
                    }
                    // 下载请求先给 300 KiB（跨过 256 KiB 落盘批次，进度可见），再挂住。
                    let first = slice.len().min(300 * 1024);
                    let _ = s.write_all(&slice[..first]);
                    let _ = s.flush();
                    while !release.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
            }
        });
        (format!("http://{addr}/big.bin"), handle)
    }

    #[tokio::test]
    async fn parallel_download_uses_ranges_and_matches_digest() {
        let total = 5_000_000usize;
        let body: Vec<u8> = (0..total as u32).map(|i| (i % 251) as u8).collect();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (url, _h) = spawn_parallel_server(body.clone(), log.clone());
        let dir = tmpdir("parallel");
        let http = Http::new("", None).unwrap();
        let mut spec = spec_for(&url, &dir);
        spec.sha256 = Some(hex::encode(Sha256::digest(&body)));
        spec.size = Some(total as u64);

        let outcome = run(&http, &spec, Arc::new(DownloadControl::default()), |_p| {}).await;
        let path = match outcome {
            Outcome::Done {
                path, size, sha_ok, ..
            } => {
                assert_eq!(size, total as u64);
                assert_eq!(sha_ok, Some(true));
                path
            }
            other => panic!("分片下载应成功，实际 {other:?}"),
        };
        assert_eq!(std::fs::read(&path).unwrap(), body);
        let ranges = log.lock().unwrap().clone();
        for seg in plan_segments(total as u64, parallel_conns(total as u64)) {
            assert!(
                ranges.contains(&(seg.start, seg.end - 1)),
                "缺少分片 {}-{} 的 Range 请求: {ranges:?}",
                seg.start,
                seg.end - 1
            );
        }
        assert!(!dir.join("big.bin.part").exists());
        assert!(!part_meta_path(&dir.join("big.bin.part")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn parallel_resume_only_fetches_unfinished_parts() {
        let total = 4u64 * 1024 * 1024;
        let body: Vec<u8> = (0..total).map(|i| ((i * 7 + 3) % 251) as u8).collect();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (url, _h) = spawn_parallel_server(body.clone(), log.clone());
        let dir = tmpdir("parallel-resume");
        let http = Http::new("", None).unwrap();

        let segs = plan_segments(total, 4);
        let mut done = vec![0u64; segs.len()];
        done[0] = segs[0].end - segs[0].start; // 第一片已完成
        done[1] = 300_000; // 第二片做了一半
        let mut part = vec![0u8; total as usize];
        for (i, seg) in segs.iter().enumerate() {
            let s = seg.start as usize;
            let e = (seg.start + done[i]) as usize;
            part[s..e].copy_from_slice(&body[s..e]);
        }
        let part_path = dir.join("big.bin.part");
        std::fs::write(&part_path, &part).unwrap();
        let expected = hex::encode(Sha256::digest(&body));
        let stored: Vec<SegmentState> = segs
            .iter()
            .enumerate()
            .map(|(i, s)| SegmentState {
                start: s.start,
                end: s.end,
                done: done[i],
            })
            .collect();
        write_part_meta(
            &part_path,
            &PartMeta {
                version: 2,
                url_hash: hash_url(&url),
                sha256: Some(expected.clone()),
                etag: None,
                last_modified: None,
                total: Some(total),
                segments: Some(stored),
            },
        )
        .await
        .unwrap();

        let mut spec = spec_for(&url, &dir);
        spec.sha256 = Some(expected);
        spec.size = Some(total);
        let outcome = run(&http, &spec, Arc::new(DownloadControl::default()), |_p| {}).await;
        match outcome {
            Outcome::Done {
                path, sha_ok, size, ..
            } => {
                assert_eq!(size, total);
                assert_eq!(sha_ok, Some(true));
                assert_eq!(std::fs::read(&path).unwrap(), body);
            }
            other => panic!("分片续传应成功，实际 {other:?}"),
        }
        // 去掉开头那次 128 KiB 测速探测，只看真正的分片请求。
        let starts: Vec<u64> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, e)| !(*s == 0 && *e + 1 == PROBE_BYTES))
            .map(|(s, _)| *s)
            .collect();
        // 已完成的第一片与第二片已完成的前缀都不应重新请求。
        assert!(!starts.contains(&0), "不应从 0 重新下载: {starts:?}");
        assert!(starts.contains(&(segs[1].start + 300_000)), "{starts:?}");
        assert!(starts.contains(&segs[2].start), "{starts:?}");
        assert!(starts.contains(&segs[3].start), "{starts:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn parallel_pause_keeps_partial_segments_for_resume() {
        let total = 4u64 * 1024 * 1024;
        let body: Vec<u8> = (0..total).map(|i| (i % 241) as u8).collect();
        let release = Arc::new(AtomicBool::new(false));
        let (url, _h) = spawn_gated_server(body.clone(), release.clone());
        let dir = tmpdir("parallel-pause");
        let http = Arc::new(Http::new("", None).unwrap());
        let mut spec = spec_for(&url, &dir);
        spec.sha256 = Some(hex::encode(Sha256::digest(&body)));
        spec.size = Some(total);
        let control = Arc::new(DownloadControl::default());
        let task_control = control.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
        let mut task = tokio::spawn(async move {
            let http = http.clone();
            run(&http, &spec, task_control, move |p| {
                let _ = tx.send(p.downloaded);
            })
            .await
        });
        let saw_progress = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(done) = rx.recv().await {
                if done > 0 {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        assert!(saw_progress, "暂停前应观测到分片进度");
        // 给几个分片一点时间都拿到首批数据（网关每次给 16 KiB 就挂住）。
        tokio::time::sleep(Duration::from_millis(250)).await;
        control.pause_now();
        let outcome = tokio::time::timeout(Duration::from_secs(3), &mut task)
            .await
            .expect("暂停应立即唤醒分片 worker")
            .unwrap();
        release.store(true, Ordering::Relaxed);

        let paused = match outcome {
            Outcome::Canceled {
                paused,
                downloaded,
                total: t,
            } => {
                assert!(paused);
                assert!(downloaded > 0 && downloaded < t, "downloaded={downloaded}");
                downloaded
            }
            other => panic!("应当暂停，实际 {other:?}"),
        };
        let meta = read_part_meta(&dir.join("big.bin.part"))
            .await
            .expect("应留下分片断点元数据");
        assert_eq!(meta.version, 2);
        let segs = meta.segments.expect("v2 元数据应含 segments");
        assert!(segments_valid(&segs, total));
        let sum: u64 = segs.iter().map(|s| s.done).sum();
        assert_eq!(sum, paused, "断点记录的进度应与返回的已下载字节一致");
        assert!(meta.total == Some(total));
        assert_eq!(
            std::fs::metadata(dir.join("big.bin.part")).unwrap().len(),
            total
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// 镜像（primary）返回 503 时，同一个分片应立刻切到官方地址把它下完。
    #[tokio::test]
    async fn segment_switches_to_official_when_mirror_fails() {
        let body: Vec<u8> = (0..200_000u32).map(|i| (i % 239) as u8).collect();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (official_url, _h) = spawn_parallel_server(body.clone(), log.clone());
        let (mirror_url, _bad) = spawn_raw_response(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        );
        let dir = tmpdir("segment-fallback");
        let part_path = dir.join("big.bin.part");
        std::fs::write(&part_path, vec![0u8; body.len()]).unwrap();
        let args = Arc::new(WorkerArgs {
            client: Http::new("", None).unwrap().download_client().clone(),
            part_path: part_path.clone(),
            primary: mirror_url,
            fallback: official_url,
            referer: None,
            cookie: None,
            control: Arc::new(DownloadControl::default()),
            done: Arc::new(vec![AtomicU64::new(0)]),
            total: body.len() as u64,
        });
        let (_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let seg = SegmentState {
            start: 0,
            end: body.len() as u64,
            done: 0,
        };
        run_segment(0, seg, args.clone(), &mut stop_rx)
            .await
            .expect("镜像失败后应切到官方把分片下完");
        assert_eq!(args.done[0].load(Ordering::Relaxed), body.len() as u64);
        assert_eq!(std::fs::read(&part_path).unwrap(), body);
        assert!(
            !log.lock().unwrap().is_empty(),
            "应真的向官方发出了 Range 请求"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn falls_back_to_single_stream_when_range_is_ignored() {
        let body: Vec<u8> = (0..120_000u32).map(|i| (i % 251) as u8).collect();
        let (url, _h) = spawn_server(body.clone(), None, false);
        let dir = tmpdir("no-range-big");
        let http = Http::new("", None).unwrap();
        let mut spec = spec_for(&url, &dir);
        // 元数据声称是大文件，于是会先探测；但服务端忽略 Range → 退回单流。
        spec.size = Some(8 * 1024 * 1024);
        let outcome = run(&http, &spec, Arc::new(DownloadControl::default()), |_p| {}).await;
        match outcome {
            Outcome::Done { path, size, .. } => {
                assert_eq!(size, body.len() as u64);
                assert_eq!(std::fs::read(&path).unwrap(), body);
            }
            other => panic!("应退回单流下载成功，实际 {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
