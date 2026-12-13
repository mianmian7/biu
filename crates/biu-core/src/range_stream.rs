//! On-demand HTTP `Range` random-access audio stream with bounded LRU block cache and
//! background read-ahead prefetching.
//!
//! Used for long or large audio streams (e.g. 2-hour+ live concerts and >1 GiB Hi-Res FLAC)
//! so playback starts immediately without downloading the whole file to disk and seeking to
//! any timestamp only fetches the target byte range.

use crate::bili::{BILI_ORIGIN, BILI_REFERER};
use crate::media_cache::{media_content_type, valid_content_type};
use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{Client, Response, StatusCode};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, watch};
use url::Url;

/// First Range probe size: 64 KiB covers `ftyp + moov + sidx` for multi-hour Bilibili fMP4s
/// in a single round-trip.
const INITIAL_PROBE_BYTES: u64 = 64 * 1024;
/// On-demand chunk size (512 KiB: ~21 s of 192 kbps AAC, ~2.5 s of 1.6 Mbps Hi-Res FLAC).
pub const RANGE_CHUNK_SIZE: u64 = 512 * 1024;
/// Maximum number of 512 KiB chunks retained in memory (~6 MiB cap per stream).
const MAX_CACHED_CHUNKS: usize = 12;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);
const BODY_TIMEOUT: Duration = Duration::from_secs(30);
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(10);
const RETRY_BACKOFF: [Duration; 2] = [Duration::from_millis(50), Duration::from_millis(150)];

/// Refresh the URLs for the same encoded stream. The client may reflect updated proxy settings.
pub type RangeUrlRefresh =
    Box<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(Vec<Url>, Client)>> + Send>> + Send + Sync>;

#[derive(Clone)]
struct Mirrors {
    urls: Arc<[Url]>,
    client: Client,
    preferred: usize,
}

type ChunkResult = Result<Arc<[u8]>, String>;

#[derive(Default)]
struct ChunkCache {
    chunks: HashMap<u64, Arc<[u8]>>,
    order: VecDeque<u64>,
    in_flight: HashMap<u64, watch::Receiver<Option<ChunkResult>>>,
}

impl ChunkCache {
    fn get(&mut self, idx: u64) -> Option<Arc<[u8]>> {
        let data = self.chunks.get(&idx)?.clone();
        if self.order.back() != Some(&idx) {
            self.order.retain(|&k| k != idx);
            self.order.push_back(idx);
        }
        Some(data)
    }

    fn insert(&mut self, idx: u64, data: Arc<[u8]>) {
        self.order.retain(|&k| k != idx);
        self.order.push_back(idx);
        self.chunks.insert(idx, data);
        while self.order.len() > MAX_CACHED_CHUNKS {
            if let Some(oldest) = self.order.pop_front() {
                self.chunks.remove(&oldest);
            }
        }
    }
}

/// Shared handle to an HTTP `Range`-backed remote audio stream.
pub struct RemoteRangeSource {
    mirrors: AsyncMutex<Mirrors>,
    allowed_check: Box<dyn Fn(&Url) -> bool + Send + Sync>,
    refresh: Option<RangeUrlRefresh>,
    rt: tokio::runtime::Handle,
    total_bytes: u64,
    content_type: String,
    hint_ext: Option<String>,
    /// Pinned initial bytes (`[0 .. initial_header.len())`) from the probe request.
    initial_header: Arc<[u8]>,
    aborted: AtomicBool,
    cache: Mutex<ChunkCache>,
}

impl std::fmt::Debug for RemoteRangeSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteRangeSource")
            .field("total_bytes", &self.total_bytes)
            .field("content_type", &self.content_type)
            .field("hint_ext", &self.hint_ext)
            .finish()
    }
}

impl RemoteRangeSource {
    /// Probe `urls` with a `Range: bytes=0-65535` request to verify `206 Partial Content`
    /// support, discover the exact file size, and warm the container header (`ftyp + moov + sidx`).
    pub async fn probe(
        urls: Vec<Url>,
        client: Client,
        rt: tokio::runtime::Handle,
        allowed_check: impl Fn(&Url) -> bool + Send + Sync + 'static,
        cancel: Option<Arc<AtomicBool>>,
        refresh: Option<RangeUrlRefresh>,
    ) -> Result<Arc<Self>> {
        let allowed_urls: Vec<Url> = urls.into_iter().filter(|u| allowed_check(u)).collect();
        ensure!(!allowed_urls.is_empty(), "audio source is not allowlisted");

        let mut last_err = None;
        for (idx, url) in allowed_urls.iter().enumerate() {
            if cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
                bail!("range probe cancelled");
            }
            match probe_single_url(url, &client, cancel.as_deref()).await {
                Ok((total_bytes, content_type, initial_header)) => {
                    let hint_ext = Path::new(url.path())
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(|e| e.to_ascii_lowercase());
                    return Ok(Arc::new(Self {
                        mirrors: AsyncMutex::new(Mirrors {
                            urls: Arc::from(allowed_urls),
                            client,
                            preferred: idx,
                        }),
                        allowed_check: Box::new(allowed_check),
                        refresh,
                        rt,
                        total_bytes,
                        content_type,
                        hint_ext,
                        initial_header: Arc::from(initial_header),
                        aborted: AtomicBool::new(false),
                        cache: Mutex::new(ChunkCache::default()),
                    }));
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("HTTP Range streaming unavailable")))
    }

    /// Total byte length of the remote audio stream.
    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn content_type(&self) -> &str {
        &self.content_type
    }

    pub fn hint_extension(&self) -> Option<String> {
        self.hint_ext.clone()
    }

    /// Abort any in-flight or future reads/prefetches for this stream (e.g. on track switch).
    pub fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
    }

    /// Blocking random-access read starting at `offset`, cancellable within ~10 ms.
    pub fn read_at(
        self: &Arc<Self>,
        offset: u64,
        out: &mut [u8],
        cancel: &[Arc<AtomicBool>],
    ) -> io::Result<usize> {
        self.check_cancel(cancel)?;
        if out.is_empty() || offset >= self.total_bytes {
            return Ok(0);
        }

        // Fast path 1: serve pinned header bytes directly from RAM.
        let hdr_len = self.initial_header.len() as u64;
        if offset < hdr_len {
            let start = offset as usize;
            let n = out.len().min(self.initial_header.len() - start);
            out[..n].copy_from_slice(&self.initial_header[start..start + n]);
            return Ok(n);
        }

        let chunk_idx = offset / RANGE_CHUNK_SIZE;
        let within = (offset - self.chunk_start(chunk_idx)) as usize;
        let chunk = self.get_chunk_blocking(chunk_idx, cancel)?;
        if within >= chunk.len() {
            return Ok(0);
        }
        let n = out.len().min(chunk.len() - within);
        out[..n].copy_from_slice(&chunk[within..within + n]);

        // Prefetch the next sequential chunk in the background for gapless playback.
        let next_idx = chunk_idx + 1;
        if next_idx <= (self.total_bytes - 1) / RANGE_CHUNK_SIZE
            && !self.aborted.load(Ordering::Acquire)
        {
            self.prefetch_chunk(next_idx);
        }
        Ok(n)
    }

    fn check_cancel(&self, cancel: &[Arc<AtomicBool>]) -> io::Result<()> {
        if self.aborted.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "remote range stream aborted",
            ));
        }
        if cancel.iter().any(|c| c.load(Ordering::Acquire)) {
            return Err(io::Error::other("streaming read cancelled"));
        }
        Ok(())
    }

    fn prefetch_chunk(self: &Arc<Self>, chunk_idx: u64) {
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if cache.chunks.contains_key(&chunk_idx) || cache.in_flight.contains_key(&chunk_idx) {
            return;
        }
        self.spawn_chunk_locked(&mut cache, chunk_idx);
    }

    fn get_chunk_blocking(
        self: &Arc<Self>,
        chunk_idx: u64,
        cancel: &[Arc<AtomicBool>],
    ) -> io::Result<Arc<[u8]>> {
        let mut rx = {
            let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(hit) = cache.get(chunk_idx) {
                return Ok(hit);
            }
            if let Some(existing) = cache.in_flight.get(&chunk_idx) {
                existing.clone()
            } else {
                self.spawn_chunk_locked(&mut cache, chunk_idx)
            }
        };

        let (tx, wait_rx) = std::sync::mpsc::sync_channel::<ChunkResult>(1);
        let waiter_handle = self.rt.spawn(async move {
            loop {
                if let Some(res) = rx.borrow_and_update().clone() {
                    let _ = tx.send(res);
                    return;
                }
                if rx.changed().await.is_err() {
                    let _ = tx.send(Err("chunk fetch dropped".into()));
                    return;
                }
            }
        });

        loop {
            match wait_rx.recv_timeout(CANCEL_POLL_INTERVAL) {
                Ok(result) => {
                    self.check_cancel(cancel)?;
                    return result.map_err(io::Error::other);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if let Err(err) = self.check_cancel(cancel) {
                        waiter_handle.abort();
                        return Err(err);
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("chunk fetch channel closed"));
                }
            }
        }
    }

    fn spawn_chunk_locked(
        self: &Arc<Self>,
        cache: &mut ChunkCache,
        chunk_idx: u64,
    ) -> watch::Receiver<Option<ChunkResult>> {
        let (tx, rx) = watch::channel(None);
        cache.in_flight.insert(chunk_idx, rx.clone());
        let this = self.clone();
        self.rt.spawn(async move {
            let res = this
                .fetch_chunk(chunk_idx)
                .await
                .map_err(|e| format!("{e:#}"));
            let mut cache = this.cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Ok(ref data) = res {
                cache.insert(chunk_idx, data.clone());
            }
            cache.in_flight.remove(&chunk_idx);
            let _ = tx.send(Some(res));
        });
        rx
    }

    fn chunk_start(&self, chunk_idx: u64) -> u64 {
        // The probe already pinned the start of the first block.
        (chunk_idx * RANGE_CHUNK_SIZE).max(self.initial_header.len() as u64)
    }

    async fn fetch_chunk(&self, chunk_idx: u64) -> Result<Arc<[u8]>> {
        let start = self.chunk_start(chunk_idx);
        ensure!(start < self.total_bytes, "chunk offset past end of stream");
        let end = (chunk_idx * RANGE_CHUNK_SIZE)
            .saturating_add(RANGE_CHUNK_SIZE - 1)
            .min(self.total_bytes - 1);
        let mut mirrors = self.mirrors.lock().await.clone();
        let mut refreshed = false;
        let mut refresh_error = None;
        let mut backoffs = RETRY_BACKOFF.into_iter();
        loop {
            let mut last_error = None;
            let mut expired = false;
            let mut transient = false;
            for offset in 0..mirrors.urls.len() {
                ensure!(
                    !self.aborted.load(Ordering::Acquire),
                    "remote range stream aborted"
                );
                let index = (mirrors.preferred + offset) % mirrors.urls.len();
                let result = fetch_range_slice(
                    &mirrors.urls[index],
                    &mirrors.client,
                    start,
                    end,
                    self.total_bytes,
                    &self.aborted,
                )
                .await;
                match result {
                    Ok(bytes) => {
                        let mut current = self.mirrors.lock().await;
                        if Arc::ptr_eq(&current.urls, &mirrors.urls) {
                            current.preferred = index;
                        }
                        return Ok(Arc::from(bytes));
                    }
                    Err(err) => {
                        let http = err.downcast_ref::<reqwest::Error>();
                        let status = http.and_then(reqwest::Error::status);
                        expired |= matches!(status, Some(StatusCode::FORBIDDEN | StatusCode::GONE));
                        transient |= status.is_some_and(|s| {
                            s.is_server_error()
                                || matches!(
                                    s,
                                    StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                                )
                        }) || http.is_some_and(|e| {
                            e.is_timeout()
                                || e.is_connect()
                                || e.is_body()
                                || e.is_decode()
                                || e.is_request() && status.is_none()
                        }) || err.is::<tokio::time::error::Elapsed>()
                            || err
                                .downcast_ref::<io::Error>()
                                .is_some_and(|e| e.kind() == io::ErrorKind::UnexpectedEof);
                        last_error = Some(err);
                    }
                }
            }
            if expired
                && !refreshed
                && let Some(refresh) = &self.refresh
            {
                refreshed = true;
                match self.refresh_mirrors(&mirrors, refresh).await {
                    Ok(updated) => {
                        mirrors = updated;
                        continue;
                    }
                    Err(err) => refresh_error = Some(err),
                }
            }
            if transient && let Some(delay) = backoffs.next() {
                run_cancellable(Some(&self.aborted), tokio::time::sleep(delay)).await?;
                mirrors = self.mirrors.lock().await.clone();
                continue;
            }
            return Err(refresh_error
                .or(last_error)
                .unwrap_or_else(|| anyhow!("no audio mirrors")));
        }
    }

    async fn refresh_mirrors(&self, stale: &Mirrors, refresh: &RangeUrlRefresh) -> Result<Mirrors> {
        // Serialize playurl refreshes across prefetch and foreground reads.
        let mut current = run_cancellable(Some(&self.aborted), self.mirrors.lock()).await?;
        if Arc::ptr_eq(&current.urls, &stale.urls) {
            let (urls, client) = run_cancellable(
                Some(&self.aborted),
                tokio::time::timeout(RESPONSE_TIMEOUT, refresh()),
            )
            .await??
            .context("refresh audio playurl")?;
            let urls: Vec<_> = urls
                .into_iter()
                .filter(|url| (self.allowed_check)(url))
                .collect();
            ensure!(
                !urls.is_empty(),
                "refreshed audio source is not allowlisted"
            );
            *current = Mirrors {
                urls: Arc::from(urls),
                client,
                preferred: 0,
            };
        }
        Ok(current.clone())
    }
}

async fn probe_single_url(
    url: &Url,
    client: &reqwest::Client,
    cancel: Option<&AtomicBool>,
) -> Result<(u64, String, Vec<u8>)> {
    let resp = request_range(client, url, 0, INITIAL_PROBE_BYTES - 1, cancel).await?;
    let (start, end, total) = response_range(&resp)?;
    ensure!(
        start == 0 && end == (INITIAL_PROBE_BYTES - 1).min(total - 1),
        "unexpected probe range"
    );
    let content_type = media_content_type(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        url.path(),
    );
    ensure!(
        valid_content_type(&content_type),
        "unexpected audio content type"
    );
    let bytes = read_body(resp, (end + 1) as usize, cancel).await?;
    Ok((total, content_type, bytes))
}

async fn fetch_range_slice(
    url: &Url,
    client: &Client,
    start: u64,
    end: u64,
    total: u64,
    aborted: &AtomicBool,
) -> Result<Vec<u8>> {
    let resp = request_range(client, url, start, end, Some(aborted)).await?;
    ensure!(
        response_range(&resp)? == (start, end, total),
        "mismatched Content-Range"
    );
    read_body(resp, (end - start + 1) as usize, Some(aborted)).await
}

async fn request_range(
    client: &Client,
    url: &Url,
    start: u64,
    end: u64,
    cancel: Option<&AtomicBool>,
) -> Result<Response> {
    let req = client
        .get(url.clone())
        .header("Referer", BILI_REFERER)
        .header("Origin", BILI_ORIGIN)
        .header("Accept-Encoding", "identity")
        .header("Range", format!("bytes={start}-{end}"))
        .send();
    let resp = run_cancellable(cancel, tokio::time::timeout(RESPONSE_TIMEOUT, req))
        .await??
        .map_err(reqwest::Error::without_url)?
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    ensure!(
        resp.status() == StatusCode::PARTIAL_CONTENT,
        "unexpected range HTTP status {}",
        resp.status()
    );
    ensure!(
        resp.headers()
            .get_all("content-encoding")
            .iter()
            .all(|v| v.to_str().is_ok_and(|e| e.eq_ignore_ascii_case("identity"))),
        "unexpected audio content encoding"
    );
    Ok(resp)
}

fn response_range(resp: &Response) -> Result<(u64, u64, u64)> {
    let mut headers = resp.headers().get_all("content-range").iter();
    let value = headers.next().context("missing Content-Range header")?;
    ensure!(headers.next().is_none(), "multiple Content-Range headers");
    parse_content_range(value.to_str()?)
}

async fn read_body(
    mut resp: Response,
    expected_len: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>> {
    run_cancellable(
        cancel,
        tokio::time::timeout(BODY_TIMEOUT, async {
            let mut bytes = Vec::with_capacity(expected_len);
            while let Some(part) = resp.chunk().await.map_err(reqwest::Error::without_url)? {
                ensure!(
                    part.len() <= expected_len - bytes.len(),
                    "oversized range body"
                );
                bytes.extend_from_slice(&part);
            }
            if bytes.len() != expected_len {
                return Err(
                    io::Error::new(io::ErrorKind::UnexpectedEof, "incomplete range body").into(),
                );
            }
            Ok(bytes)
        }),
    )
    .await??
}

async fn run_cancellable<T>(
    cancel: Option<&AtomicBool>,
    operation: impl Future<Output = T>,
) -> Result<T> {
    let Some(cancel) = cancel else {
        return Ok(operation.await);
    };
    if cancel.load(Ordering::Acquire) {
        bail!("remote range stream aborted");
    }
    tokio::select! {
        biased;
        () = async {
            while !cancel.load(Ordering::Acquire) {
                tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
            }
        } => bail!("remote range stream aborted"),
        res = operation => Ok(res),
    }
}

/// Parse `Content-Range: bytes <start>-<end>/<total>`.
pub fn parse_content_range(header: &str) -> Result<(u64, u64, u64)> {
    let spec = header
        .trim()
        .strip_prefix("bytes ")
        .with_context(|| format!("invalid Content-Range: {header}"))?;
    let (range_part, total_part) = spec
        .split_once('/')
        .with_context(|| format!("invalid Content-Range: {header}"))?;
    let (start_s, end_s) = range_part
        .split_once('-')
        .with_context(|| format!("invalid Content-Range: {header}"))?;
    let start: u64 = start_s.trim().parse()?;
    let end: u64 = end_s.trim().parse()?;
    let total: u64 = total_part.trim().parse()?;
    ensure!(
        start <= end && end < total,
        "invalid Content-Range bounds: {header}"
    );
    Ok((start, end, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parses_valid_content_range_headers() {
        assert_eq!(
            parse_content_range("bytes 0-1023/1899400768").unwrap(),
            (0, 1023, 1_899_400_768)
        );
        assert!(parse_content_range("bytes 0-1023/*").is_err());
        assert!(parse_content_range("bytes 10-5/100").is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probes_and_serves_random_access_ranges_with_mirror_failover() -> Result<()> {
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..(RANGE_CHUNK_SIZE as usize * 2 + 12345))
                .map(|i| (i % 251) as u8)
                .collect(),
        );
        let (base, server) =
            serve_ranges(
                payload.clone(),
                |path, _| {
                    if path == "/bad.m4s" { 503 } else { 206 }
                },
            )
            .await?;

        let client = reqwest::Client::builder().no_proxy().build()?;
        let urls = vec![base.join("bad.m4s")?, base.join("good.m4s")?];
        let remote = RemoteRangeSource::probe(
            urls,
            client,
            tokio::runtime::Handle::current(),
            |_| true,
            None,
            None,
        )
        .await?;
        assert_eq!(remote.total_bytes(), payload.len() as u64);
        assert_eq!(remote.hint_extension().as_deref(), Some("m4s"));

        // Verify header read (from RAM) + far-offset random read + tail read on blocking thread.
        let r2 = remote.clone();
        let expected = payload.clone();
        tokio::task::spawn_blocking(move || {
            let mut buf = vec![0u8; 4096];
            let n = r2.read_at(0, &mut buf, &[]).unwrap();
            assert_eq!(n, 4096);
            assert_eq!(&buf[..], &expected[..4096]);

            let far = RANGE_CHUNK_SIZE + 777;
            let n = r2.read_at(far, &mut buf, &[]).unwrap();
            assert_eq!(n, 4096);
            assert_eq!(&buf[..], &expected[far as usize..far as usize + 4096]);

            let tail_off = expected.len() as u64 - 500;
            let n = r2.read_at(tail_off, &mut buf, &[]).unwrap();
            assert_eq!(n, 500);
            assert_eq!(&buf[..500], &expected[tail_off as usize..]);
        })
        .await?;

        remote.abort();
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn retries_transient_chunk_failure() -> Result<()> {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = attempts.clone();
        let (base, server) = serve_ranges(test_payload(), move |_, probe| {
            if !probe && count.fetch_add(1, Ordering::Relaxed) == 0 {
                503
            } else {
                206
            }
        })
        .await?;
        let remote = test_probe(base.join("test.m4s")?, None).await?;
        assert_chunk(remote).await?;
        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn refreshes_expired_chunk_url() -> Result<()> {
        let refreshes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = refreshes.clone();
        let (base, server) = serve_ranges(test_payload(), |path, probe| {
            if !probe && path == "/expired.m4s" {
                403
            } else {
                206
            }
        })
        .await?;
        let fresh = base.join("fresh.m4s")?;
        let refresh: RangeUrlRefresh = Box::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
            let fresh = fresh.clone();
            Box::pin(async move { Ok((vec![fresh], Client::builder().no_proxy().build()?)) })
        });
        let remote = test_probe(base.join("expired.m4s")?, Some(refresh)).await?;
        assert_chunk(remote).await?;
        assert_eq!(refreshes.load(Ordering::Relaxed), 1);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn rejects_partial_content_with_missing_or_inconsistent_range() -> Result<()> {
        let (base, server) = serve_ranges(test_payload(), |_, _| 206).await?;
        for (path, expected) in [
            ("missing-range.m4s", "missing Content-Range"),
            ("wrong-range.m4s", "mismatched Content-Range"),
        ] {
            let remote = test_probe(base.join(path)?, None).await?;
            let err = tokio::task::spawn_blocking(move || {
                remote.read_at(RANGE_CHUNK_SIZE, &mut [0], &[]).unwrap_err()
            })
            .await?;
            assert!(err.to_string().contains(expected), "{err}");
        }
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn cancels_blocked_chunk_read() -> Result<()> {
        let requested = Arc::new(tokio::sync::Notify::new());
        let notify = requested.clone();
        let (base, server) = serve_ranges(test_payload(), move |_, probe| {
            if probe {
                206
            } else {
                notify.notify_one();
                0
            }
        })
        .await?;
        let remote = test_probe(base.join("stall.m4s")?, None).await?;
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let reader = remote.clone();
        let read = tokio::task::spawn_blocking(move || {
            reader.read_at(RANGE_CHUNK_SIZE, &mut [0], &[flag])
        });
        tokio::time::timeout(Duration::from_secs(2), requested.notified()).await?;
        // Bound the polling interval independently of hosted runner scheduling.
        assert!(CANCEL_POLL_INTERVAL <= Duration::from_millis(10));
        cancel.store(true, Ordering::Release);
        let err = tokio::time::timeout(Duration::from_secs(1), read)
            .await??
            .expect_err("read should be cancelled");
        assert_eq!(err.to_string(), "streaming read cancelled");
        remote.abort();
        server.abort();
        Ok(())
    }

    fn test_payload() -> Arc<Vec<u8>> {
        Arc::new(vec![42; RANGE_CHUNK_SIZE as usize + 1024])
    }

    async fn test_probe(
        url: Url,
        refresh: Option<RangeUrlRefresh>,
    ) -> Result<Arc<RemoteRangeSource>> {
        RemoteRangeSource::probe(
            vec![url],
            Client::builder().no_proxy().build()?,
            tokio::runtime::Handle::current(),
            |_| true,
            None,
            refresh,
        )
        .await
    }

    async fn assert_chunk(remote: Arc<RemoteRangeSource>) -> Result<()> {
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            let mut byte = [0];
            assert_eq!(remote.read_at(RANGE_CHUNK_SIZE, &mut byte, &[])?, 1);
            assert_eq!(byte, [42]);
            Ok(())
        })
        .await??;
        Ok(())
    }

    async fn serve_ranges(
        data: Arc<Vec<u8>>,
        status: impl Fn(&str, bool) -> u16 + Send + Sync + 'static,
    ) -> Result<(Url, tokio::task::JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let status = Arc::new(status);
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = data.clone();
                let status = status.clone();
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    while !req.ends_with(b"\r\n\r\n") {
                        let Ok(b) = sock.read_u8().await else {
                            return;
                        };
                        req.push(b);
                    }
                    let text = String::from_utf8_lossy(&req);
                    let range_line = text
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .unwrap_or("");
                    let spec = range_line
                        .split_once(':')
                        .map(|(_, v)| v.trim())
                        .unwrap_or("")
                        .strip_prefix("bytes=")
                        .unwrap_or("0-0");
                    let (s, e) = spec.split_once('-').unwrap();
                    let start: usize = s.parse().unwrap();
                    let end: usize = e.parse::<usize>().unwrap().min(data.len() - 1);
                    let path = text.split_whitespace().nth(1).unwrap();
                    let probe = e == "65535";
                    match status(path, probe) {
                        206 => {}
                        0 => {
                            let _ = sock.read_u8().await;
                            return;
                        }
                        code => {
                            let hdr = format!(
                                "HTTP/1.1 {code} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            return;
                        }
                    }
                    let slice = &data[start..=end];
                    let range_header = match (probe, path) {
                        (false, "/missing-range.m4s") => String::new(),
                        (false, "/wrong-range.m4s") => format!(
                            "Content-Range: bytes {start}-{}/{}\r\n",
                            end - 1,
                            data.len()
                        ),
                        _ => format!("Content-Range: bytes {start}-{end}/{}\r\n", data.len()),
                    };
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/mp4\r\n{range_header}Content-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(slice).await;
                });
            }
        });

        Ok((Url::parse(&format!("http://{addr}/"))?, server))
    }
}
