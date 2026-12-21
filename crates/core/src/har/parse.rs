//! HAR 1.2 serde shapes, URL parsing/normalization, timestamp parsing, and byte/timing math.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Top-level HAR 1.2 archive document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawHar {
    pub log: RawLog,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawLog {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub pages: Vec<RawPage>,
    pub entries: Vec<RawEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawPage {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, rename = "startedDateTime")]
    pub started_date_time: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawEntry {
    #[serde(default)]
    pub pageref: Option<String>,
    #[serde(default, rename = "startedDateTime")]
    pub started_date_time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<f64>,
    pub request: RawRequest,
    pub response: RawResponse,
    #[serde(default)]
    pub timings: Option<RawTimings>,
}

fn default_unknown_size() -> i64 {
    -1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawRequest {
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, rename = "httpVersion")]
    pub http_version: String,
    #[serde(default)]
    pub headers: Vec<RawNameValue>,
    #[serde(default, rename = "queryString")]
    pub query_string: Vec<RawNameValue>,
    #[serde(default)]
    pub cookies: Vec<RawCookie>,
    #[serde(default = "default_unknown_size", rename = "headersSize")]
    pub headers_size: i64,
    #[serde(default = "default_unknown_size", rename = "bodySize")]
    pub body_size: i64,
    #[serde(default, rename = "postData")]
    pub post_data: Option<RawPostData>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawPostData {
    #[serde(default, rename = "mimeType")]
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub params: Vec<RawPostParam>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawPostParam {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default, rename = "fileName", skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(default, rename = "contentType", skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawResponse {
    #[serde(default)]
    pub status: u16,
    #[serde(default, rename = "statusText")]
    pub status_text: String,
    #[serde(default)]
    pub headers: Vec<RawNameValue>,
    #[serde(default)]
    pub cookies: Vec<RawCookie>,
    #[serde(default)]
    pub content: RawContent,
    #[serde(default = "default_unknown_size", rename = "headersSize")]
    pub headers_size: i64,
    #[serde(default = "default_unknown_size", rename = "bodySize")]
    pub body_size: i64,
    #[serde(default, rename = "_transferSize")]
    pub transfer_size: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawContent {
    #[serde(default)]
    pub size: i64,
    #[serde(default, rename = "mimeType")]
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawNameValue {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawCookie {
    pub name: String,
    #[serde(default)]
    pub value: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default, rename = "httpOnly")]
    pub http_only: Option<bool>,
    #[serde(default)]
    pub secure: Option<bool>,
    #[serde(default, rename = "sameSite")]
    pub same_site: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct RawTimings {
    #[serde(default)]
    pub blocked: Option<f64>,
    #[serde(default)]
    pub dns: Option<f64>,
    #[serde(default)]
    pub connect: Option<f64>,
    #[serde(default)]
    pub send: Option<f64>,
    #[serde(default)]
    pub wait: Option<f64>,
    #[serde(default)]
    pub receive: Option<f64>,
}

/// Parsed URL components without requiring external URL crates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedUrl {
    pub scheme: String,
    pub authority: String,
    pub host: String,
    pub path: String,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

impl ParsedUrl {
    /// Parse an HTTP/HTTPS/WS URL into its components.
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let (scheme_raw, rest) = trimmed.split_once("://")?;
        if scheme_raw.is_empty()
            || !scheme_raw
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return None;
        }
        let (before_frag, fragment) = match rest.split_once('#') {
            Some((a, b)) => (a, Some(b.to_string())),
            None => (rest, None),
        };
        let (before_query, query) = match before_frag.split_once('?') {
            Some((a, b)) => (a, Some(b.to_string())),
            None => (before_frag, None),
        };
        let (authority, path) = match before_query.find('/') {
            Some(idx) => (
                before_query.get(..idx).unwrap_or_default(),
                before_query.get(idx..).unwrap_or("/"),
            ),
            None => (before_query, "/"),
        };
        if authority.is_empty() {
            return None;
        }
        let host = extract_host(authority);
        if host.is_empty() {
            return None;
        }
        Some(Self {
            scheme: scheme_raw.to_ascii_lowercase(),
            authority: authority.to_string(),
            host,
            path: path.to_string(),
            query,
            fragment,
        })
    }

    /// Reassemble the URL from its components.
    pub(crate) fn to_url_string(&self) -> String {
        let mut out = format!("{}://{}{}", self.scheme, self.authority, self.path);
        if let Some(q) = &self.query {
            out.push('?');
            out.push_str(q);
        }
        if let Some(f) = &self.fragment {
            out.push('#');
            out.push_str(f);
        }
        out
    }

    /// Query parameters as `(name, value)` pairs in original order.
    pub(crate) fn query_pairs(&self) -> Vec<(String, String)> {
        let Some(q) = &self.query else {
            return Vec::new();
        };
        parse_query_pairs(q)
    }
}

/// Extract lowercase hostname from authority (`user@host:port`, `[::1]:8080`, `api.example.dev:443`).
fn extract_host(authority: &str) -> String {
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if let Some(rest) = host_port.strip_prefix('[') {
        if let Some((ipv6, _)) = rest.split_once(']') {
            return ipv6.to_ascii_lowercase();
        }
    }
    host_port
        .split_once(':')
        .map_or(host_port, |(h, _)| h)
        .to_ascii_lowercase()
}

/// Parse `k=v&k2=v2` query strings into `(name, value)` pairs.
pub(crate) fn parse_query_pairs(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (part.to_string(), String::new()),
        })
        .collect()
}

/// Reassemble `(name, value)` pairs back into a query string.
pub(crate) fn format_query_pairs(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| if v.is_empty() { k.clone() } else { format!("{k}={v}") })
        .collect::<Vec<_>>()
        .join("&")
}

/// Decode `%XX` percent-escapes (and `+` as space) iteratively up to 4 passes for secret-name/value matching.
pub(crate) fn percent_decode_query(raw: &str) -> String {
    percent_decode_iter(raw, true)
}

/// Decode `%XX` percent-escapes iteratively up to 4 passes for URL path segments (preserving `+`).
pub(crate) fn percent_decode_path(raw: &str) -> String {
    percent_decode_iter(raw, false)
}

fn percent_decode_iter(raw: &str, plus_as_space: bool) -> String {
    let mut cur = raw.to_string();
    for _ in 0..4 {
        let next = percent_decode_once(&cur, plus_as_space);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur
}

fn percent_decode_once(raw: &str, plus_as_space: bool) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            if let (Some(&hi), Some(&lo)) = (bytes.get(i + 1), bytes.get(i + 2)) {
                if let (Some(h), Some(l)) = (hex_nibble(hi), hex_nibble(lo)) {
                    out.push((h << 4) | l);
                    i += 3;
                    continue;
                }
            }
        }
        if plus_as_space && b == b'+' {
            out.push(b' ');
        } else {
            out.push(b);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Sanitize a HAR filename stem into a deterministic screen identifier (`[a-z0-9-]`).
pub(crate) fn sanitize_screen_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "screen".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Normalize path segments that look like per-entity IDs (numeric, UUID, long hex) into `:id` for N+1 grouping.
pub(crate) fn normalize_path_template(path: &str) -> String {
    if path.is_empty() || path == "/" {
        return "/".to_string();
    }
    let mut parts = Vec::new();
    for seg in path.split('/') {
        if seg.is_empty() {
            parts.push(String::new());
        } else if looks_like_id_segment(seg) {
            parts.push(":id".to_string());
        } else {
            parts.push(seg.to_string());
        }
    }
    let joined = parts.join("/");
    if joined.starts_with('/') {
        joined
    } else {
        format!("/{joined}")
    }
}

fn looks_like_id_segment(seg: &str) -> bool {
    if seg.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if is_uuid(seg) {
        return true;
    }
    seg.len() >= 16 && seg.chars().all(|c| c.is_ascii_hexdigit())
}

fn is_uuid(s: &str) -> bool {
    if s.len() != 36 {
        return false;
    }
    s.bytes().enumerate().all(|(idx, b)| {
        if matches!(idx, 8 | 13 | 18 | 23) {
            b == b'-'
        } else {
            b.is_ascii_hexdigit()
        }
    })
}

/// Deterministic transfer bytes for one HAR entry (handling HAR's `-1` sentinel for unknown sizes).
pub(crate) fn entry_bytes(entry: &RawEntry) -> u64 {
    let resp_bytes = if let Some(transfer) = entry.response.transfer_size.filter(|&v| v >= 0) {
        u64::try_from(transfer).unwrap_or(0)
    } else {
        let headers = non_neg_u64(entry.response.headers_size);
        let body = if entry.response.body_size >= 0 {
            non_neg_u64(entry.response.body_size)
        } else {
            non_neg_u64(entry.response.content.size)
        };
        headers.saturating_add(body)
    };
    let req_headers = non_neg_u64(entry.request.headers_size);
    let req_body = non_neg_u64(entry.request.body_size);
    resp_bytes.saturating_add(req_headers).saturating_add(req_body)
}

/// Deterministic response payload size for unbounded-response detection.
pub(crate) fn response_payload_bytes(entry: &RawEntry) -> u64 {
    let content = non_neg_u64(entry.response.content.size);
    let body = non_neg_u64(entry.response.body_size);
    let transfer = entry.response.transfer_size.map_or(0, non_neg_u64);
    content.max(body).max(transfer)
}

fn non_neg_u64(v: i64) -> u64 {
    u64::try_from(v).unwrap_or(0)
}

/// Deterministic duration in milliseconds for one HAR entry.
pub(crate) fn entry_time_ms(entry: &RawEntry) -> f64 {
    if let Some(time) = entry.time {
        if time.is_finite() && time > 0.0 {
            return time;
        }
    }
    sum_timings(entry.timings.as_ref())
}

fn sum_timings(timings: Option<&RawTimings>) -> f64 {
    let Some(t) = timings else {
        return 0.0;
    };
    [t.blocked, t.dns, t.connect, t.send, t.wait, t.receive]
        .into_iter()
        .flatten()
        .filter(|v| v.is_finite() && *v > 0.0)
        .sum()
}

/// Parse an RFC 3339 timestamp with optional fractional seconds into unix milliseconds.
pub(crate) fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let secs = crate::host::parse_rfc3339(s)?;
    let ms = parse_fractional_ms(s).unwrap_or(0);
    secs.checked_mul(1_000)?.checked_add(ms)
}

fn parse_fractional_ms(s: &str) -> Option<i64> {
    let (_, time_part) = s.trim().split_once(['T', ' '])?;
    let (_, frac_and_tz) = time_part.split_once('.')?;
    let digits: String = frac_and_tz.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return Some(0);
    }
    let mut padded = digits;
    while padded.len() < 3 {
        padded.push('0');
    }
    padded.get(..3)?.parse::<i64>().ok()
}

/// Convert `u64` to `f64` without `as` casts (exact up to 2^53).
pub(crate) fn u64_to_f64(v: u64) -> f64 {
    let hi = u32::try_from(v >> 32).unwrap_or(u32::MAX);
    let lo = u32::try_from(v & u64::from(u32::MAX)).unwrap_or(0);
    f64::from(hi) * 4_294_967_296.0 + f64::from(lo)
}

/// Convert a non-negative finite `f64` milliseconds value to rounded `u64` without `as` casts.
pub(crate) fn f64_to_u64_rounded(v: f64) -> u64 {
    if !v.is_finite() || v <= 0.0 {
        return 0;
    }
    format!("{:.0}", v.round()).parse::<u64>().unwrap_or(u64::MAX)
}

/// Maximum bytes retained for `request.postData.text` inside a repro issue's embedded HAR entry.
const MAX_REPRO_POST_TEXT_BYTES: usize = 1024;
/// Hard cap on the rendered HAR entry JSON embedded in a repro issue body (well below GitHub's 65,536-char limit).
const MAX_REPRO_ENTRY_JSON_BYTES: usize = 16 * 1024;

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = s.get(..end).unwrap_or_default();
    let omitted = s.len().saturating_sub(end);
    format!("{prefix}... <truncated {omitted} bytes>")
}

fn render_bounded_entry(entry: &RawEntry) -> String {
    let rendered = serde_json::to_string_pretty(entry).unwrap_or_else(|_| Value::Null.to_string());
    if rendered.len() > MAX_REPRO_ENTRY_JSON_BYTES {
        truncate_utf8(&rendered, MAX_REPRO_ENTRY_JSON_BYTES)
    } else {
        rendered
    }
}

/// Render a scrubbed HAR entry as bounded deterministic JSON safe for repro issue bodies.
///
/// Omits `response.content.text` (preventing multi-MiB `UnboundedResponse` payloads from blowing up tracker
/// body limits and avoiding posting response payloads to public trackers) and caps `request.postData.text`.
pub(crate) fn entry_to_json(entry: &RawEntry) -> String {
    let mut trimmed = entry.clone();
    if let Some(text) = &trimmed.response.content.text {
        trimmed.response.content.text = Some(format!("<omitted {} bytes>", text.len()));
        trimmed.response.content.encoding = None;
    }
    if let Some(post) = &mut trimmed.request.post_data {
        if let Some(text) = &post.text {
            if text.len() > MAX_REPRO_POST_TEXT_BYTES {
                post.text = Some(truncate_utf8(text, MAX_REPRO_POST_TEXT_BYTES));
            }
        }
    }
    render_bounded_entry(&trimmed)
}

fn is_safe_perf_request_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "accept"
            | "accept-encoding"
            | "content-type"
            | "content-length"
            | "cache-control"
            | "if-none-match"
            | "if-modified-since"
            | "range"
    )
}

fn is_safe_perf_response_header(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "content-type"
            | "content-length"
            | "content-encoding"
            | "cache-control"
            | "etag"
            | "last-modified"
            | "transfer-encoding"
            | "vary"
            | "age"
    )
}

fn strip_secret_query_pairs(raw_query: &str) -> Option<String> {
    let kept: Vec<(String, String)> = parse_query_pairs(raw_query)
        .into_iter()
        .filter(|(k, v)| !super::scrub::is_secret_or_redacted_pair(k, v))
        .collect();
    if kept.is_empty() {
        None
    } else {
        Some(format_query_pairs(&kept))
    }
}

fn strip_security_evidence_from_url(raw: &str) -> String {
    if let Some(mut parsed) = ParsedUrl::parse(raw) {
        if let Some((_, host_port)) = parsed.authority.rsplit_once('@') {
            parsed.authority = host_port.to_string();
        }
        parsed.path = super::scrub::scrub_path_str(&parsed.path, None);
        parsed.query = parsed.query.as_deref().and_then(strip_secret_query_pairs);
        parsed.fragment = None;
        return parsed.to_url_string();
    }
    let before_frag = raw.split_once('#').map_or(raw, |(a, _)| a);
    match before_frag.split_once('?') {
        Some((path, q)) => {
            let clean_path = super::scrub::scrub_path_str(path, None);
            match strip_secret_query_pairs(q) {
                Some(clean_q) => format!("{clean_path}?{clean_q}"),
                None => clean_path,
            }
        }
        None => super::scrub::scrub_path_str(before_frag, None),
    }
}

/// Render a scrubbed HAR entry for performance findings (`UnboundedResponse`, `NPlusOne`), stripping all
/// security-sensitive evidence (CORS/cookie/auth/referrer headers, cookies, secret/redacted query params,
/// URL userinfo/fragments, and request/response bodies) so public filing cannot disclose security findings.
pub(crate) fn perf_entry_to_json(entry: &RawEntry) -> String {
    let mut trimmed = entry.clone();
    trimmed.request.url = strip_security_evidence_from_url(&trimmed.request.url);
    trimmed
        .request
        .query_string
        .retain(|q| !super::scrub::is_secret_or_redacted_pair(&q.name, &q.value));
    trimmed.request.headers.retain(|h| is_safe_perf_request_header(&h.name));
    trimmed.request.cookies.clear();
    if let Some(post) = &mut trimmed.request.post_data {
        post.params.clear();
        post.encoding = None;
        if let Some(text) = &post.text {
            post.text = Some(format!("<omitted {} bytes>", text.len()));
        }
    }
    trimmed
        .response
        .headers
        .retain(|h| is_safe_perf_response_header(&h.name));
    trimmed.response.cookies.clear();
    if let Some(text) = &trimmed.response.content.text {
        trimmed.response.content.text = Some(format!("<omitted {} bytes>", text.len()));
        trimmed.response.content.encoding = None;
    }
    render_bounded_entry(&trimmed)
}

/// Defense-in-depth sanitizer for performance finding entry JSON before filing on a public tracker.
pub(crate) fn sanitize_perf_entry_json(raw_json: &str) -> String {
    match serde_json::from_str::<RawEntry>(raw_json) {
        Ok(entry) => perf_entry_to_json(&entry),
        Err(_) => raw_json.to_string(),
    }
}

/// Whether `path` points to a typical static asset (excluded from N+1 API fan-out heuristics).
pub(crate) fn is_static_asset_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [
        ".js", ".mjs", ".cjs", ".css", ".map", ".png", ".jpg", ".jpeg", ".gif", ".webp", ".avif", ".svg", ".ico",
        ".woff", ".woff2", ".ttf", ".eot", ".otf",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_urls_and_normalizes_id_segments() {
        let u = ParsedUrl::parse(
            "https://Api.Example.Dev:8443/v1/users/42/orders/550e8400-e29b-41d4-a716-446655440000?page=1#top",
        );
        let Some(u) = u else {
            return;
        };
        assert_eq!(u.scheme, "https");
        assert_eq!(u.host, "api.example.dev");
        assert_eq!(normalize_path_template(&u.path), "/v1/users/:id/orders/:id");
        assert_eq!(u.query_pairs(), vec![("page".into(), "1".into())]);
    }

    #[test]
    fn parses_rfc3339_with_milliseconds() {
        let a = parse_rfc3339_ms("2026-12-20T10:00:00.250Z");
        let b = parse_rfc3339_ms("2026-12-20T10:00:01.750Z");
        assert_eq!(a.zip(b).map(|(x, y)| y - x), Some(1500));
    }

    #[test]
    fn sanitizes_screen_names_deterministically() {
        assert_eq!(sanitize_screen_name("Home Page (Mobile)"), "home-page-mobile");
        assert_eq!(sanitize_screen_name("checkout_v2"), "checkout-v2");
        assert_eq!(sanitize_screen_name("___"), "screen");
    }

    #[test]
    fn entry_bytes_falls_back_to_content_size_when_body_size_is_omitted() -> anyhow::Result<()> {
        let omitted: RawEntry = serde_json::from_str(
            r#"{"request":{"method":"GET","url":"https://app.example/"},"response":{"status":200,"content":{"size":3100000}}}"#,
        )?;
        assert_eq!(omitted.response.body_size, -1);
        assert_eq!(entry_bytes(&omitted), 3_100_000);

        let negative: RawEntry = serde_json::from_str(
            r#"{"request":{"method":"GET","url":"https://app.example/"},"response":{"status":200,"headersSize":250,"bodySize":-1,"_transferSize":-1,"content":{"size":3100000}}}"#,
        )?;
        assert_eq!(entry_bytes(&negative), 3_100_250);

        let explicit_zero: RawEntry = serde_json::from_str(
            r#"{"request":{"method":"GET","url":"https://app.example/"},"response":{"status":304,"headersSize":120,"bodySize":0,"content":{"size":5000}}}"#,
        )?;
        assert_eq!(entry_bytes(&explicit_zero), 120);

        let transfer: RawEntry = serde_json::from_str(
            r#"{"request":{"method":"GET","url":"https://app.example/"},"response":{"status":200,"bodySize":1000,"_transferSize":1200,"content":{"size":5000}}}"#,
        )?;
        assert_eq!(entry_bytes(&transfer), 1200);
        Ok(())
    }

    #[test]
    fn entry_bytes_includes_request_header_bytes() -> anyhow::Result<()> {
        let req_and_resp_headers: RawEntry = serde_json::from_str(
            r#"{"request":{"method":"GET","url":"https://app.example/","headersSize":512},"response":{"status":200,"headersSize":100,"bodySize":0,"content":{"size":0}}}"#,
        )?;
        assert_eq!(entry_bytes(&req_and_resp_headers), 612);

        let with_transfer_and_req_body: RawEntry = serde_json::from_str(
            r#"{"request":{"method":"POST","url":"https://app.example/","headersSize":512,"bodySize":256},"response":{"status":200,"_transferSize":100,"content":{"size":0}}}"#,
        )?;
        assert_eq!(entry_bytes(&with_transfer_and_req_body), 868);

        let negative_req_headers: RawEntry = serde_json::from_str(
            r#"{"request":{"method":"GET","url":"https://app.example/","headersSize":-1,"bodySize":-1},"response":{"status":200,"headersSize":100,"bodySize":0,"content":{"size":0}}}"#,
        )?;
        assert_eq!(entry_bytes(&negative_req_headers), 100);
        Ok(())
    }

    #[test]
    fn entry_time_ms_falls_back_to_timings_when_time_is_omitted() -> anyhow::Result<()> {
        let omitted: RawEntry = serde_json::from_str(
            r#"{"request":{"method":"GET","url":"https://app.example/"},"response":{"status":200},"timings":{"dns":-1,"wait":1250}}"#,
        )?;
        assert_eq!(omitted.time, None);
        assert_eq!(entry_time_ms(&omitted), 1250.0);

        let negative: RawEntry = serde_json::from_str(
            r#"{"time":-1,"request":{"method":"GET","url":"https://app.example/"},"response":{"status":200},"timings":{"send":15,"wait":1200,"receive":35}}"#,
        )?;
        assert_eq!(entry_time_ms(&negative), 1250.0);

        let zero_with_timings: RawEntry = serde_json::from_str(
            r#"{"time":0,"request":{"method":"GET","url":"https://app.example/"},"response":{"status":200},"timings":{"wait":900}}"#,
        )?;
        assert_eq!(entry_time_ms(&zero_with_timings), 900.0);

        let explicit_pos: RawEntry = serde_json::from_str(
            r#"{"time":42.5,"request":{"method":"GET","url":"https://app.example/"},"response":{"status":200},"timings":{"wait":1250}}"#,
        )?;
        assert_eq!(entry_time_ms(&explicit_pos), 42.5);

        let zero_no_timings: RawEntry = serde_json::from_str(
            r#"{"time":0,"request":{"method":"GET","url":"https://app.example/"},"response":{"status":200}}"#,
        )?;
        assert_eq!(entry_time_ms(&zero_no_timings), 0.0);
        Ok(())
    }
}
