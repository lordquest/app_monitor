//! Resumable HTTP downloader.
//!
//! Design notes:
//! * bytes go to `<name>.part`; the file is renamed only after it is complete and
//!   (when GitHub published a digest) SHA-256 verified;
//! * a `.part` left behind by a cancelled/paused task is resumed with `Range`
//!   on the next run, which is also how "暂停 → 继续" works;
//! * progress is pushed to the UI at most ~7 times per second.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
    let mut last_total;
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
    let valid = meta.as_ref().is_some_and(|m| {
        m.version == 1
            && m.url_hash == hash_url(url)
            && m.sha256.as_deref() == sha256
            && m.total.is_none_or(|total| len <= total)
    });
    if valid {
        return Ok((file, len, meta));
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
            },
        )
        .await
        .unwrap();
        let sidecar = std::fs::read_to_string(part_meta_path(&first.part_path)).unwrap();
        assert!(!sidecar.contains("example.test"), "断点元数据不应保存原始签名 URL");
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
}
