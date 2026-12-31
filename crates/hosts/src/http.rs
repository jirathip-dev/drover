use crate::cache::{monotonic_now, CacheEntry, CacheLookup, HostCache};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ETAG, IF_NONE_MATCH, LINK, RETRY_AFTER};
use reqwest::Method;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_STALE_GRACE: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub timeout: Option<Duration>,
}

impl HttpRequest {
    #[must_use]
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: "GET".into(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
            timeout: None,
        }
    }

    #[must_use]
    pub(crate) fn with_method(method: &str, url: impl Into<String>, body: Option<String>) -> Self {
        Self {
            method: method.to_string(),
            url: url.into(),
            headers: Vec::new(),
            body,
            timeout: None,
        }
    }

    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
    pub etag: Option<String>,
    pub retry_after_secs: Option<u64>,
    pub ratelimit_remaining: Option<u64>,
    pub ratelimit_reset: Option<u64>,
    pub link_next: Option<String>,
}

/// Pooled HTTP/2 client running on a dedicated background Tokio runtime so sync and `spawn_blocking` callers never collide with outer runtimes.
pub struct HttpPool {
    tx: tokio::sync::mpsc::UnboundedSender<IoJob>,
}

struct IoJob {
    reqs: Vec<HttpRequest>,
    deadline: Duration,
    reply: std::sync::mpsc::SyncSender<Vec<Result<HttpResponse>>>,
}

static SHARED_POOL: OnceLock<Result<HttpPool, String>> = OnceLock::new();

impl HttpPool {
    pub fn shared() -> Result<&'static Self> {
        match SHARED_POOL.get_or_init(|| Self::new().map_err(|e| format!("{e:#}"))) {
            Ok(pool) => Ok(pool),
            Err(err) => Err(anyhow!("initializing HTTP pool: {err}")),
        }
    }

    fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent("drover/0.1")
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .timeout(DEFAULT_REQUEST_TIMEOUT)
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Duration::from_secs(90))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building pooled reqwest client")?;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<IoJob>();
        std::thread::Builder::new()
            .name("drover-hosts-io".into())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                else {
                    return;
                };
                rt.block_on(async move {
                    while let Some(job) = rx.recv().await {
                        let c = client.clone();
                        tokio::spawn(async move {
                            let res = run_batch(c, job.reqs, job.deadline).await;
                            drop(job.reply.send(res));
                        });
                    }
                });
            })
            .context("spawning drover-hosts-io thread")?;
        Ok(Self { tx })
    }

    pub fn send(&self, req: HttpRequest) -> Result<HttpResponse> {
        let timeout = req.timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT);
        let mut results = self.send_many(vec![req], timeout + Duration::from_secs(2));
        results
            .pop()
            .unwrap_or_else(|| Err(anyhow!("HTTP pool returned no response")))
    }

    pub(crate) fn send_many(&self, reqs: Vec<HttpRequest>, deadline: Duration) -> Vec<Result<HttpResponse>> {
        if reqs.is_empty() {
            return Vec::new();
        }
        let count = reqs.len();
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        if self
            .tx
            .send(IoJob {
                reqs,
                deadline,
                reply: reply_tx,
            })
            .is_err()
        {
            return (0..count)
                .map(|_| Err(anyhow!("drover-hosts-io worker exited")))
                .collect();
        }
        reply_rx
            .recv_timeout(deadline + Duration::from_secs(5))
            .unwrap_or_else(|_| {
                (0..count)
                    .map(|_| Err(Outage(format!("HTTP batch timed out after {}s", deadline.as_secs())).into()))
                    .collect()
            })
    }

    pub(crate) fn cached_get(
        &self,
        cache: &HostCache,
        cache_key: &str,
        req: HttpRequest,
        fresh_ttl: Duration,
    ) -> Result<String> {
        cached_get_with(cache, cache_key, req, fresh_ttl, |req| self.send(req))
    }
}

#[derive(Debug)]
pub(crate) struct Outage(String);

impl std::fmt::Display for Outage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Outage {}

fn answered_status(error: &str) -> Option<(u16, bool)> {
    let (before, rest) = error.split_once("HTTP ")?;
    let status = rest.get(..3)?.parse().ok()?;
    Some((status, before.ends_with("rate-limited (")))
}

/// The host answered with a clear no. Any other error leaves open what it did or will do.
pub fn is_refused(err: &anyhow::Error) -> bool {
    answered_status(&err.to_string()).is_some_and(|(status, _)| (400..=499).contains(&status)) && !is_temporary(err)
}

/// Whether the host may accept the same request later: it did not answer, was too busy, or had an internal error.
#[must_use]
pub fn is_temporary(err: &anyhow::Error) -> bool {
    let unanswered = err
        .chain()
        .any(|cause| cause.is::<Outage>() || cause.downcast_ref::<reqwest::Error>().is_some_and(|e| !e.is_builder()));
    unanswered
        || answered_status(&err.to_string())
            .is_some_and(|(status, limited)| limited || matches!(status, 408 | 425 | 429 | 500..=599))
}

/// Whether the host may have received the request and acted on it, although no answer came back.
#[must_use]
pub fn may_have_arrived(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let sent = |e: &reqwest::Error| !e.is_builder() && !e.is_connect();
        cause.is::<Outage>() || cause.downcast_ref::<reqwest::Error>().is_some_and(sent)
    })
}

pub(crate) fn ensure_ready(cache: &HostCache) -> Result<()> {
    match cache.backoff_reason(monotonic_now()) {
        Some(reason) => Err(Outage(format!("host backed off ({reason})")).into()),
        None => Ok(()),
    }
}

pub(crate) fn guarded_read(cache: &HostCache, send: impl FnOnce() -> Result<HttpResponse>) -> Result<HttpResponse> {
    ensure_ready(cache)?;
    let now = monotonic_now();
    let resp = send().map_err(|err| {
        cache.record_transport_failure(now);
        Outage(format!("{err:#}"))
    })?;
    let status = resp.status;
    if is_rate_limited(&resp) {
        cache.record_rate_limit(now, rate_limit_wait(&resp), format!("HTTP {status}"));
        return Err(Outage(format!("host rate-limited (HTTP {status}): {}", trim_err(&resp.body))).into());
    }
    if status >= 500 {
        cache.record_transport_failure(now);
        return Err(Outage(format!("HTTP {status} from host: {}", trim_err(&resp.body))).into());
    }
    Ok(resp)
}

fn fresh_or_stale(
    cache: &HostCache,
    cache_key: &str,
    now: Duration,
) -> std::result::Result<String, Option<CacheEntry>> {
    match cache.lookup(cache_key, now) {
        CacheLookup::Fresh(entry) => Ok(entry.body),
        CacheLookup::BackedOff { stale, .. } => Err(stale),
        CacheLookup::Stale(entry) => Err(Some(entry)),
        CacheLookup::Miss => Err(None),
    }
}

fn recent_body(stale: Option<CacheEntry>, now: Duration) -> Option<String> {
    stale
        .filter(|e| now.saturating_sub(e.fetched_at) <= DEFAULT_STALE_GRACE)
        .map(|e| e.body)
}

pub(crate) fn cached_read(
    cache: &HostCache,
    cache_key: &str,
    fresh_ttl: Duration,
    read: impl FnOnce() -> Result<String>,
) -> Result<String> {
    let now = monotonic_now();
    let stale = match fresh_or_stale(cache, cache_key, now) {
        Ok(body) => return Ok(body),
        Err(stale) => stale,
    };
    match read() {
        Ok(body) => {
            cache.store(cache_key.to_string(), body.clone(), None, now, fresh_ttl);
            Ok(body)
        }
        Err(err) if err.is::<Outage>() => recent_body(stale, now).ok_or(err),
        Err(err) => Err(err),
    }
}

pub(crate) fn cached_get_with(
    cache: &HostCache,
    cache_key: &str,
    mut req: HttpRequest,
    fresh_ttl: Duration,
    send: impl FnOnce(HttpRequest) -> Result<HttpResponse>,
) -> Result<String> {
    let now = monotonic_now();
    let stale = match fresh_or_stale(cache, cache_key, now) {
        Ok(body) => return Ok(body),
        Err(stale) => stale,
    };
    if let Some(etag) = stale.as_ref().and_then(|e| e.etag.clone()) {
        req.headers.push((IF_NONE_MATCH.as_str().to_string(), etag));
    }
    let resp = match guarded_read(cache, || send(req)) {
        Ok(resp) => resp,
        Err(err) => return recent_body(stale, now).ok_or(err),
    };
    if resp.status == 304 {
        if let Some(body) = cache.touch_not_modified(cache_key, now, fresh_ttl) {
            return Ok(body);
        }
    }
    if (200..300).contains(&resp.status) {
        cache.store(cache_key.to_string(), resp.body.clone(), resp.etag, now, fresh_ttl);
        return Ok(resp.body);
    }
    bail!("HTTP {} from host: {}", resp.status, trim_err(&resp.body));
}

async fn run_batch(
    client: reqwest::Client,
    requests: Vec<HttpRequest>,
    deadline: Duration,
) -> Vec<Result<HttpResponse>> {
    let mut handles = Vec::with_capacity(requests.len());
    for req in requests {
        let c = client.clone();
        handles.push(tokio::spawn(async move {
            match tokio::time::timeout(deadline, send_one(&c, req)).await {
                Ok(outcome) => outcome,
                Err(_) => Err(Outage(format!("HTTP request timed out after {}s", deadline.as_secs())).into()),
            }
        }));
    }
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        match h.await {
            Ok(outcome) => out.push(outcome),
            Err(err) => out.push(Err(anyhow!("HTTP task failed: {err}"))),
        }
    }
    out
}

async fn send_one(client: &reqwest::Client, req: HttpRequest) -> Result<HttpResponse> {
    let method =
        Method::from_bytes(req.method.as_bytes()).with_context(|| format!("invalid HTTP method {}", req.method))?;
    let mut builder = client.request(method, &req.url);
    let mut headers = HeaderMap::new();
    for (k, v) in req.headers {
        let name = HeaderName::from_bytes(k.as_bytes()).with_context(|| format!("invalid header name {k}"))?;
        let val = HeaderValue::from_str(&v).with_context(|| format!("invalid header value for {k}"))?;
        headers.insert(name, val);
    }
    builder = builder.headers(headers);
    if let Some(body) = req.body {
        builder = builder.body(body);
    }
    if let Some(timeout) = req.timeout {
        builder = builder.timeout(timeout);
    }
    let resp = builder
        .send()
        .await
        .with_context(|| format!("HTTP {} {}", req.method, req.url))?;
    let status = resp.status().as_u16();
    let etag = resp
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string);
    let retry_after_secs = resp
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let ratelimit_remaining = resp
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let ratelimit_reset = resp
        .headers()
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let link_next = resp
        .headers()
        .get(LINK)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_link_next);
    let body = resp.text().await.context("reading HTTP response body")?;
    Ok(HttpResponse {
        status,
        body,
        etag,
        retry_after_secs,
        ratelimit_remaining,
        ratelimit_reset,
        link_next,
    })
}

pub(crate) fn is_rate_limited(resp: &HttpResponse) -> bool {
    if resp.status == 429 {
        return true;
    }
    if resp.status == 403 {
        if resp.ratelimit_remaining == Some(0) || resp.retry_after_secs.is_some() {
            return true;
        }
        let lower = resp.body.to_ascii_lowercase();
        if lower.contains("rate limit") || lower.contains("secondary rate") {
            return true;
        }
    }
    false
}

pub(crate) fn rate_limit_wait(resp: &HttpResponse) -> Duration {
    if let Some(secs) = resp.retry_after_secs {
        return Duration::from_secs(secs.clamp(5, 300));
    }
    if let Some(reset) = resp.ratelimit_reset {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        if reset > now {
            return Duration::from_secs(reset.saturating_sub(now).clamp(5, 300));
        }
    }
    Duration::from_secs(30)
}

pub(crate) fn parse_link_next(header: &str) -> Option<String> {
    for part in header.split(',') {
        let trimmed = part.trim();
        if !trimmed.contains("rel=\"next\"") && !trimmed.contains("rel=next") {
            continue;
        }
        let rest = trimmed.strip_prefix('<')?;
        let (url, _) = rest.split_once('>')?;
        if !url.is_empty() {
            return Some(url.to_string());
        }
    }
    None
}

pub(crate) fn trim_err(body: &str) -> String {
    let clean: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.len() > 240 {
        format!("{}...", clean.chars().take(240).collect::<String>())
    } else {
        clean
    }
}

#[must_use]
pub(crate) fn b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = usize::from(chunk.first().copied().unwrap_or(0));
        let b1 = usize::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = usize::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        if let Some(&c) = TABLE.get((n >> 18) & 0x3f) {
            out.push(char::from(c));
        }
        if let Some(&c) = TABLE.get((n >> 12) & 0x3f) {
            out.push(char::from(c));
        }
        if chunk.len() > 1 {
            if let Some(&c) = TABLE.get((n >> 6) & 0x3f) {
                out.push(char::from(c));
            }
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            if let Some(&c) = TABLE.get(n & 0x3f) {
                out.push(char::from(c));
            }
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_link_next_header() {
        let header = r#"<https://api.github.com/repos/o/r/issues?page=2>; rel="next", <https://api.github.com/repos/o/r/issues?page=5>; rel="last""#;
        assert_eq!(
            parse_link_next(header).as_deref(),
            Some("https://api.github.com/repos/o/r/issues?page=2")
        );
        assert_eq!(parse_link_next(r#"<https://x>; rel="prev""#), None);
    }

    #[test]
    fn encodes_basic_pat_as_standard_base64() {
        assert_eq!(b64_encode(b":secret-pat"), "OnNlY3JldC1wYXQ=");
        assert_eq!(b64_encode(b"a"), "YQ==");
        assert_eq!(b64_encode(b"ab"), "YWI=");
    }
}
