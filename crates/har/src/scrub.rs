//! HAR secret scrubbing and the [`Scrubbed`] newtype (ADR `docs/architecture/ratchet-jobs`, §5).
//!
//! Nothing counts, attaches, or inspects a HAR except through [`Scrubbed`]. Raw HAR files on disk
//! are deleted immediately upon ingestion so raw secrets never persist.

use super::parse::{
    format_query_pairs, parse_query_pairs, percent_decode_path, percent_decode_query, sanitize_screen_name, ParsedUrl,
    RawCookie, RawEntry, RawHar, RawNameValue, RawPostData,
};
use anyhow::{Context, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::Path;

pub const REDACTED: &str = drover_laws::public_guard::REDACTED;
const SECRET_QUERY_LABEL: &str = "query";

/// A HAR archive whose secrets (auth headers, cookies, secret query values, URL-carrying headers,
/// and matching body fields) have been redacted. Only [`scrub_json`] and [`scrub_file`] can construct one.
#[derive(Debug, Clone)]
pub struct Scrubbed {
    screen: String,
    har: RawHar,
    /// Per-entry list of query parameter **names** (never values) whose values were redacted as secrets.
    secret_url_params: Vec<Vec<String>>,
    /// Per-entry one-way SHA-256 fingerprint of raw `(method, url, post_data)` computed before redaction so
    /// requests differing only by redacted secret values are not conflated in `net-dupes`. Never serialized.
    entry_fingerprints: Vec<[u8; 32]>,
}

impl Scrubbed {
    /// Sanitized screen name (`[a-z0-9-]`).
    #[must_use]
    pub fn screen(&self) -> &str {
        &self.screen
    }

    /// Serialize the scrubbed HAR back to JSON (safe to keep or attach).
    pub fn to_json_pretty(&self) -> Result<String> {
        serde_json::to_string_pretty(&self.har).context("serializing scrubbed HAR")
    }

    pub(crate) fn entries(&self) -> &[RawEntry] {
        &self.har.log.entries
    }

    /// Whether the scrubbed capture recorded no requests.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.har.log.entries.is_empty()
    }

    pub(crate) fn secret_url_params_for(&self, idx: usize) -> &[String] {
        self.secret_url_params.get(idx).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn entry_fingerprint(&self, idx: usize) -> Option<[u8; 32]> {
        self.entry_fingerprints.get(idx).copied()
    }
}

fn update_len_prefixed(hasher: &mut Sha256, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(len.to_le_bytes());
    hasher.update(bytes);
}

fn update_opt_str(hasher: &mut Sha256, val: Option<&str>) {
    match val {
        Some(s) => {
            hasher.update([1u8]);
            update_len_prefixed(hasher, s.as_bytes());
        }
        None => hasher.update([0u8]),
    }
}

fn fingerprint_raw_entry(entry: &RawEntry) -> [u8; 32] {
    let mut hasher = Sha256::new();
    update_len_prefixed(&mut hasher, entry.request.method.trim().to_ascii_uppercase().as_bytes());
    update_len_prefixed(&mut hasher, entry.request.url.as_bytes());
    match &entry.request.post_data {
        None => hasher.update([0u8]),
        Some(post) => {
            hasher.update([1u8]);
            update_len_prefixed(&mut hasher, post.mime_type.trim().to_ascii_lowercase().as_bytes());
            let enc = post.encoding.as_deref().map(|e| e.trim().to_ascii_lowercase());
            update_opt_str(&mut hasher, enc.as_deref());
            update_opt_str(&mut hasher, post.text.as_deref());
            let param_count = u64::try_from(post.params.len()).unwrap_or(u64::MAX);
            hasher.update(param_count.to_le_bytes());
            for param in &post.params {
                update_len_prefixed(&mut hasher, param.name.as_bytes());
                update_opt_str(&mut hasher, param.value.as_deref());
                update_opt_str(&mut hasher, param.file_name.as_deref());
                update_opt_str(&mut hasher, param.content_type.as_deref());
            }
        }
    }
    hasher.finalize().into()
}

/// Parse raw HAR JSON without forwarding `serde_json::Error` display text, which can quote raw field
/// values (e.g. `invalid type: string "session=..."`) and leak credentials into stderr or drive logs.
fn parse_raw_har(screen: &str, raw_json: &str) -> Result<RawHar> {
    serde_json::from_str(raw_json).map_err(|err| {
        let kind = match err.classify() {
            serde_json::error::Category::Io => "I/O error",
            serde_json::error::Category::Syntax => "invalid JSON syntax",
            serde_json::error::Category::Data => "invalid HAR schema/field type",
            serde_json::error::Category::Eof => "unexpected end of HAR JSON",
        };
        let safe_screen = sanitize_screen_name(screen);
        anyhow::anyhow!(
            "parsing HAR for `{safe_screen}` failed ({kind} at line {}, column {})",
            err.line(),
            err.column()
        )
    })
}

/// Parse and scrub a raw HAR JSON document in memory, returning [`Scrubbed`].
pub fn scrub_json(screen: &str, raw_json: &str) -> Result<Scrubbed> {
    let mut har = parse_raw_har(screen, raw_json)?;
    for page in &mut har.log.pages {
        page.title = scrub_free_text(&page.title);
        if contains_secret_leak(&page.id).is_some() {
            page.id = scrub_free_text(&page.id);
        }
    }
    let mut secret_url_params = Vec::with_capacity(har.log.entries.len());
    let mut entry_fingerprints = Vec::with_capacity(har.log.entries.len());
    for entry in &mut har.log.entries {
        entry_fingerprints.push(fingerprint_raw_entry(entry));
        let params = scrub_entry(entry);
        secret_url_params.push(params);
    }
    Ok(Scrubbed {
        screen: sanitize_screen_name(screen),
        har,
        secret_url_params,
        entry_fingerprints,
    })
}

/// Read raw HAR `path`, delete the raw file immediately, scrub in memory, and optionally write back
/// the scrubbed JSON when `keep_scrubbed` is true.
pub(crate) fn scrub_file(path: &Path, keep_scrubbed: bool) -> Result<Scrubbed> {
    let read_res = std::fs::read_to_string(path).with_context(|| format!("reading raw HAR {}", path.display()));
    // Delete the raw file immediately so an unparseable, non-UTF-8, or interrupted run never leaves raw secrets on disk.
    let remove_res = std::fs::remove_file(path).with_context(|| format!("deleting raw HAR {}", path.display()));
    let raw = read_res?;
    remove_res?;
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("screen");
    let scrubbed = scrub_json(stem, &raw)?;
    if keep_scrubbed {
        let json = scrubbed.to_json_pretty()?;
        std::fs::write(path, json).with_context(|| format!("writing scrubbed HAR {}", path.display()))?;
    }
    Ok(scrubbed)
}

/// Scrub every `*.har` file in `dir` (sorted deterministically by filename), deleting every raw file even if an
/// earlier file fails to parse. Returns all successfully scrubbed archives alongside any per-file errors.
pub fn scrub_dir_with_errors(dir: &Path, keep_scrubbed: bool) -> Result<(Vec<Scrubbed>, Vec<anyhow::Error>)> {
    let meta = std::fs::metadata(dir).with_context(|| format!("inspecting HAR dir {}", dir.display()))?;
    if !meta.is_dir() {
        anyhow::bail!("HAR path {} is not a directory", dir.display());
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading HAR dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let is_har = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("har"));
        if entry.file_type()?.is_file() && is_har {
            files.push(path);
        }
    }
    files.sort();
    let mut out = Vec::with_capacity(files.len());
    let mut errors = Vec::new();
    for path in files {
        match scrub_file(&path, keep_scrubbed) {
            Ok(scrubbed) => out.push(scrubbed),
            Err(err) => errors.push(err),
        }
    }
    out.sort_by(|a, b| a.screen.cmp(&b.screen));
    Ok((out, errors))
}

/// Scrub every `*.har` file in `dir` (sorted deterministically by filename), deleting every raw file.
/// When `keep_scrubbed` is true, each valid file is replaced with its scrubbed JSON; otherwise raw files stay deleted.
/// Always processes all files in `dir` before returning any error so no raw HAR is left behind.
pub fn scrub_dir(dir: &Path, keep_scrubbed: bool) -> Result<Vec<Scrubbed>> {
    let (out, errors) = scrub_dir_with_errors(dir, keep_scrubbed)?;
    if let Some(err) = errors.into_iter().next() {
        return Err(err);
    }
    Ok(out)
}

fn scrub_entry(entry: &mut RawEntry) -> Vec<String> {
    let mut secret_params = BTreeSet::new();

    if let Some(pageref) = &mut entry.pageref {
        if contains_secret_leak(pageref).is_some() {
            *pageref = scrub_free_text(pageref);
        }
    }

    entry.request.url = scrub_url_string(&entry.request.url, Some(&mut secret_params));

    for q in &mut entry.request.query_string {
        if is_secret_query_name(&q.name) {
            secret_params.insert(SECRET_QUERY_LABEL.to_string());
            q.name = REDACTED.to_string();
            if !q.value.is_empty() {
                q.value = REDACTED.to_string();
            }
        } else if is_secret_param_name(&q.name) || is_secret_query_value(&q.value) {
            secret_params.insert(percent_decode_query(&q.name));
            q.value = REDACTED.to_string();
        }
    }

    scrub_headers(&mut entry.request.headers);
    scrub_headers(&mut entry.response.headers);
    scrub_cookies(&mut entry.request.cookies);
    scrub_cookies(&mut entry.response.cookies);

    if let Some(post) = &mut entry.request.post_data {
        scrub_post_data(post);
    }
    if let Some(text) = &mut entry.response.content.text {
        scrub_encoded_body(
            text,
            &mut entry.response.content.encoding,
            &entry.response.content.mime_type,
        );
    } else {
        entry.response.content.encoding = None;
    }
    if contains_secret_leak(&entry.response.status_text).is_some() {
        entry.response.status_text = scrub_free_text(&entry.response.status_text);
    }

    secret_params.into_iter().collect()
}

fn scrub_header_value(lower: &str, value: &str) -> String {
    let trimmed = value.trim();
    if lower == "cookie" {
        scrub_cookie_header(value)
    } else if lower == "set-cookie" {
        scrub_set_cookie_header(value)
    } else if is_secret_header_name(lower) || is_secret_value(value) {
        REDACTED.to_string()
    } else if is_url_header_name(lower) || trimmed.contains("://") || trimmed.starts_with('/') {
        scrub_url_header_value(lower, value)
    } else if contains_secret_leak(value).is_some() {
        scrub_free_text(value)
    } else {
        value.to_string()
    }
}

fn scrub_headers(headers: &mut [RawNameValue]) {
    for h in headers {
        if is_secret_value(&h.name) {
            h.name = REDACTED.to_string();
            h.value = REDACTED.to_string();
            continue;
        }
        let lower = h.name.trim().to_ascii_lowercase();
        h.value = scrub_header_value(&lower, &h.value);
    }
}

fn is_url_header_name(lower: &str) -> bool {
    matches!(
        lower,
        "referer"
            | "referrer"
            | "location"
            | "content-location"
            | "origin"
            | "link"
            | "refresh"
            | "x-original-url"
            | "x-rewrite-url"
            | "x-forwarded-url"
            | "x-forwarded-uri"
            | "x-request-uri"
    ) || lower.ends_with("-url")
        || lower.ends_with("-uri")
        || lower.ends_with("_url")
        || lower.ends_with("_uri")
}

fn scrub_query_pairs_str(raw_query: &str, collect_params: Option<&mut BTreeSet<String>>) -> String {
    scrub_query_pairs_str_with_label(raw_query, collect_params, SECRET_QUERY_LABEL)
}

fn scrub_query_pairs_str_with_label(
    raw_query: &str,
    mut collect_params: Option<&mut BTreeSet<String>>,
    secret_name_label: &str,
) -> String {
    let mut pairs = parse_query_pairs(raw_query);
    for (k, v) in &mut pairs {
        if is_secret_query_name(k) {
            if let Some(set) = collect_params.as_deref_mut() {
                set.insert(secret_name_label.to_string());
            }
            *k = REDACTED.to_string();
            if !v.is_empty() {
                *v = REDACTED.to_string();
            }
        } else if is_secret_param_name(k) || is_secret_query_value(v) {
            if let Some(set) = collect_params.as_deref_mut() {
                set.insert(percent_decode_query(k));
            }
            *v = REDACTED.to_string();
        }
    }
    format_query_pairs(&pairs)
}

fn scrub_fragment_str(frag: &str, collect_params: Option<&mut BTreeSet<String>>, depth: usize) -> String {
    if frag.is_empty() || frag == REDACTED {
        return frag.to_string();
    }
    if depth >= 4 || is_secret_value(frag) {
        if let Some(set) = collect_params {
            set.insert("fragment".to_string());
        }
        return REDACTED.to_string();
    }
    if frag.contains("://") || frag.starts_with('/') || frag.contains('?') || frag.contains('#') {
        return scrub_url_string_depth(frag, collect_params, depth + 1);
    }
    if frag.contains('=') {
        return scrub_query_pairs_str_with_label(frag, collect_params, "fragment");
    }
    if is_secret_query_value(frag) {
        if let Some(set) = collect_params {
            set.insert("fragment".to_string());
        }
        return REDACTED.to_string();
    }
    if frag.contains('/') {
        return scrub_path_str(frag, collect_params);
    }
    frag.to_string()
}

fn scrub_path_subpart(part: &str, collect_params: Option<&mut BTreeSet<String>>) -> String {
    if part.is_empty() || part == REDACTED {
        return part.to_string();
    }
    if part.contains('=') {
        return scrub_query_pairs_str_with_label(part, collect_params, "path");
    }
    if detect_path_token_secret(part).is_some() || contains_structured_path_secret(part) {
        if let Some(set) = collect_params {
            set.insert("path".to_string());
        }
        return REDACTED.to_string();
    }
    if part.contains(':') {
        let mut changed = false;
        let parts: Vec<String> = part
            .split(':')
            .map(|sub| {
                if detect_path_token_secret(sub).is_some() {
                    changed = true;
                    REDACTED.to_string()
                } else {
                    sub.to_string()
                }
            })
            .collect();
        if changed {
            if let Some(set) = collect_params {
                set.insert("path".to_string());
            }
            return parts.join(":");
        }
    }
    part.to_string()
}

/// Scrub secret tokens and secret matrix/key-value parameters from a URL path (`/v1/ghp_.../export`).
pub(crate) fn scrub_path_str(path: &str, mut collect_params: Option<&mut BTreeSet<String>>) -> String {
    path.split('/')
        .map(|seg| {
            if seg.is_empty() || seg == REDACTED {
                return seg.to_string();
            }
            if seg.contains(';') {
                seg.split(';')
                    .map(|part| scrub_path_subpart(part, collect_params.as_deref_mut()))
                    .collect::<Vec<_>>()
                    .join(";")
            } else {
                scrub_path_subpart(seg, collect_params.as_deref_mut())
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Scrub credentials from a full (`https://...`) or relative (`/cb?token=...#access_token=...`) URL.
fn scrub_url_string(raw: &str, collect_params: Option<&mut BTreeSet<String>>) -> String {
    scrub_url_string_depth(raw, collect_params, 0)
}

fn scrub_url_string_depth(raw: &str, mut collect_params: Option<&mut BTreeSet<String>>, depth: usize) -> String {
    if depth >= 4 {
        if let Some(set) = collect_params {
            set.insert("fragment".to_string());
        }
        return REDACTED.to_string();
    }
    if let Some(mut parsed) = ParsedUrl::parse(raw) {
        if let Some((userinfo, host_port)) = parsed.authority.rsplit_once('@') {
            if userinfo.is_empty() {
                parsed.authority = host_port.to_string();
            } else {
                if let Some(set) = collect_params.as_deref_mut() {
                    set.insert("userinfo".to_string());
                }
                parsed.authority = format!("{REDACTED}@{host_port}");
            }
        }
        parsed.path = scrub_path_str(&parsed.path, collect_params.as_deref_mut());
        if let Some(q) = &parsed.query {
            parsed.query = Some(scrub_query_pairs_str(q, collect_params.as_deref_mut()));
        }
        if let Some(f) = &parsed.fragment {
            parsed.fragment = Some(scrub_fragment_str(f, collect_params, depth + 1));
        }
        return parsed.to_url_string();
    }
    let (before_frag, frag) = match raw.split_once('#') {
        Some((a, b)) => (a, Some(b)),
        None => (raw, None),
    };
    let mut out = match before_frag.split_once('?') {
        Some((path, q)) => format!(
            "{}?{}",
            scrub_path_str(path, collect_params.as_deref_mut()),
            scrub_query_pairs_str(q, collect_params.as_deref_mut())
        ),
        None => scrub_path_str(before_frag, collect_params.as_deref_mut()),
    };
    if let Some(f) = frag {
        out.push('#');
        out.push_str(&scrub_fragment_str(f, collect_params, depth + 1));
    }
    out
}

fn scrub_url_header_value(lower: &str, raw: &str) -> String {
    if raw.contains('\n') || raw.contains('\r') {
        return raw
            .split('\n')
            .map(|line| scrub_url_header_value(lower, line.strip_suffix('\r').unwrap_or(line)))
            .collect::<Vec<_>>()
            .join("\n");
    }
    if lower == "link" {
        return scrub_link_header(raw);
    }
    if lower == "refresh" {
        return scrub_refresh_header(raw);
    }
    let trimmed = raw.trim();
    if ParsedUrl::parse(trimmed).is_some() || trimmed.starts_with('/') || trimmed.contains('?') || trimmed.contains('#')
    {
        return scrub_url_string(trimmed, None);
    }
    raw.to_string()
}

fn scrub_link_header(raw: &str) -> String {
    raw.split(',')
        .map(|item| {
            let trimmed = item.trim();
            if let Some(rest) = trimmed.strip_prefix('<') {
                if let Some((url, tail)) = rest.split_once('>') {
                    return format!("<{}>{tail}", scrub_url_string(url.trim(), None));
                }
            }
            trimmed.to_string()
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn scrub_refresh_header(raw: &str) -> String {
    raw.split(';')
        .map(|part| {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim().eq_ignore_ascii_case("url") {
                    let unquoted = v.trim().trim_matches(|c: char| matches!(c, '"' | '\''));
                    return format!("{}={}", k.trim(), scrub_url_string(unquoted, None));
                }
            }
            trimmed.to_string()
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn scrub_cookies(cookies: &mut [RawCookie]) {
    for c in cookies {
        if is_secret_value(&c.name) || contains_secret_leak(&c.name).is_some() {
            c.name = REDACTED.to_string();
        }
        if !c.value.is_empty() {
            c.value = REDACTED.to_string();
        }
        if let Some(path) = &mut c.path {
            if !path.is_empty() {
                *path = scrub_url_string(path, None);
            }
        }
        if let Some(domain) = &mut c.domain {
            if is_secret_value(domain) || contains_secret_leak(domain).is_some() {
                *domain = REDACTED.to_string();
            }
        }
        if let Some(same_site) = &mut c.same_site {
            if is_secret_value(same_site) || contains_secret_leak(same_site).is_some() {
                *same_site = REDACTED.to_string();
            }
        }
    }
}

/// Scrub a request `Cookie` header (`a=1; b=2` -> `a=<redacted>; b=<redacted>`).
fn scrub_cookie_header(raw: &str) -> String {
    raw.split([';', '\r', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('=') {
            Some((name, _)) => {
                let n = name.trim();
                let safe_name = if is_secret_value(n) { REDACTED } else { n };
                format!("{safe_name}={REDACTED}")
            }
            None => REDACTED.to_string(),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn is_rfc6265_cookie_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_graphic()
                && !matches!(
                    b,
                    b'(' | b')'
                        | b'<'
                        | b'>'
                        | b'@'
                        | b','
                        | b';'
                        | b':'
                        | b'\\'
                        | b'"'
                        | b'/'
                        | b'['
                        | b']'
                        | b'?'
                        | b'='
                        | b'{'
                        | b'}'
                )
        })
}

fn is_known_set_cookie_attr(lower: &str) -> bool {
    matches!(
        lower,
        "secure" | "httponly" | "partitioned" | "samesite" | "max-age" | "expires" | "domain" | "path" | "priority"
    )
}

fn looks_like_next_cookie_pair(rest: &str) -> bool {
    let seg = rest.split([';', ',']).next().unwrap_or_default().trim();
    let Some((name, _)) = seg.split_once('=') else {
        return false;
    };
    let name = name.trim();
    is_rfc6265_cookie_name(name) && !is_known_set_cookie_attr(&name.to_ascii_lowercase())
}

/// Split a `Set-Cookie` header value that may contain multiple newline-separated (DevTools/Playwright HAR)
/// or comma-joined cookies while preserving the weekday comma inside `Expires=Wed, 21 Oct ...`.
pub(crate) fn split_set_cookie_values(raw: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for raw_line in raw.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        let bytes = line.as_bytes();
        let mut start = 0usize;
        let mut in_cookie_val = true;
        let mut in_expires_before_comma = false;
        let mut i = 0usize;
        while let Some(&b) = bytes.get(i) {
            if b == b';' {
                in_cookie_val = false;
                let after = line.get(i + 1..).unwrap_or_default().trim_start();
                in_expires_before_comma =
                    after.len() >= 8 && after.get(..8).is_some_and(|pfx| pfx.eq_ignore_ascii_case("expires="));
            } else if b == b',' {
                if in_expires_before_comma {
                    in_expires_before_comma = false;
                } else {
                    let rest = line.get(i + 1..).unwrap_or_default();
                    if !in_cookie_val || looks_like_next_cookie_pair(rest) {
                        if let Some(chunk) = line.get(start..i).map(str::trim).filter(|s| !s.is_empty()) {
                            out.push(chunk);
                        }
                        start = i + 1;
                        in_cookie_val = true;
                        in_expires_before_comma = false;
                    }
                }
            }
            i += 1;
        }
        if let Some(tail) = line.get(start..).map(str::trim).filter(|s| !s.is_empty()) {
            out.push(tail);
        }
    }
    out
}

fn scrub_one_set_cookie(cookie: &str) -> String {
    let mut parts = cookie.split(';');
    let Some(first) = parts.next() else {
        return REDACTED.to_string();
    };
    let head = match first.split_once('=') {
        Some((name, _)) => {
            let n = name.trim();
            let safe_name = if is_secret_value(n) { REDACTED } else { n };
            format!("{safe_name}={REDACTED}")
        }
        None => REDACTED.to_string(),
    };
    let mut out = vec![head];
    for attr in parts {
        let trimmed = attr.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "secure" | "httponly" | "partitioned") {
            out.push(trimmed.to_string());
        } else if let Some((k, v)) = trimmed.split_once('=') {
            let k_trim = k.trim();
            let k_lower = k_trim.to_ascii_lowercase();
            let v_trim = v.trim();
            if k_lower == "path" {
                out.push(format!("{k_trim}={}", scrub_url_string(v_trim, None)));
            } else if matches!(
                k_lower.as_str(),
                "samesite" | "max-age" | "expires" | "domain" | "priority"
            ) {
                if is_secret_value(v_trim) || contains_secret_leak(v_trim).is_some() {
                    out.push(format!("{k_trim}={REDACTED}"));
                } else {
                    out.push(trimmed.to_string());
                }
            } else {
                // Unknown key=value attribute inside Set-Cookie: fail closed so stray cookies cannot survive.
                out.push(format!("{k_trim}={REDACTED}"));
            }
        } else if is_secret_value(trimmed) || contains_secret_leak(trimmed).is_some() {
            out.push(REDACTED.to_string());
        } else {
            out.push(trimmed.to_string());
        }
    }
    out.join("; ")
}

/// Scrub a response `Set-Cookie` header (single or multi-cookie), replacing every cookie value with
/// `<redacted>` while preserving cookie names and security attributes (`Secure`, `HttpOnly`, `SameSite=...`, `Path=...`).
fn scrub_set_cookie_header(raw: &str) -> String {
    let cookies = split_set_cookie_values(raw);
    if cookies.is_empty() {
        return if raw.trim().is_empty() {
            String::new()
        } else {
            REDACTED.to_string()
        };
    }
    cookies
        .into_iter()
        .map(scrub_one_set_cookie)
        .collect::<Vec<_>>()
        .join("\n")
}

fn scrub_post_data(post: &mut RawPostData) {
    for p in &mut post.params {
        if is_secret_query_name(&p.name) {
            p.name = REDACTED.to_string();
            if let Some(val) = &mut p.value {
                if !val.is_empty() {
                    *val = REDACTED.to_string();
                }
            }
        } else if let Some(val) = &mut p.value {
            if is_secret_param_name(&p.name) || is_secret_query_value(val) {
                *val = REDACTED.to_string();
            } else {
                let param_mime = p.content_type.as_deref().unwrap_or("");
                *val = scrub_body_text_depth(val, param_mime, 0, false);
            }
        }
        if let Some(file_name) = &mut p.file_name {
            if contains_secret_leak(file_name).is_some() {
                *file_name = scrub_free_text(file_name);
            }
        }
    }
    if let Some(text) = &mut post.text {
        scrub_encoded_body(text, &mut post.encoding, &post.mime_type);
    } else {
        post.encoding = None;
    }
}

fn decode_base64_lenient(raw: &str) -> Result<Vec<u8>> {
    let compact: String = raw.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    crate::b64::b64url_decode(&compact)
}

/// Scrub a HAR body respecting its `encoding` (`base64`, plain UTF-8, or unknown).
///
/// Base64 bodies are decoded to UTF-8 and scrubbed before retention (`encoding` is cleared);
/// non-UTF-8, malformed base64, or unknown encodings fail closed to `<redacted>`.
fn scrub_encoded_body(text: &mut String, encoding: &mut Option<String>, mime_type: &str) {
    let enc = encoding
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    match enc.as_deref() {
        None | Some("utf-8" | "utf8" | "text" | "identity") => {
            *text = scrub_body_text(text, mime_type);
        }
        Some("base64" | "base64url") => {
            *text = match decode_base64_lenient(text)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
            {
                Some(decoded) => scrub_body_text(&decoded, mime_type),
                None => REDACTED.to_string(),
            };
            *encoding = None;
        }
        Some(_) => {
            *text = REDACTED.to_string();
            *encoding = None;
        }
    }
}

fn scrub_body_text(text: &str, mime_type: &str) -> String {
    scrub_body_text_depth(text, mime_type, 0, true)
}

fn scrub_json_body(trimmed: &str, depth: usize) -> String {
    if trimmed.is_empty() {
        return String::new();
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(mut val) => {
            scrub_json_value_depth(&mut val, depth + 1);
            serde_json::to_string(&val).unwrap_or_else(|_| REDACTED.to_string())
        }
        Err(_) => REDACTED.to_string(),
    }
}

fn looks_like_truncated_json_string(trimmed: &str) -> bool {
    trimmed.starts_with('"')
        && (!trimmed.ends_with('"')
            || trimmed.len() <= 1
            || trimmed.contains("\\\"")
            || trimmed.contains(':')
            || trimmed.contains('{')
            || trimmed.contains('['))
}

fn is_redaction_placeholder_tag(tag_inside: &str) -> bool {
    tag_inside == "redacted" || tag_inside.starts_with("omitted ") || tag_inside.starts_with("truncated ")
}

fn looks_like_markup(s: &str) -> bool {
    let trimmed = s.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() || trimmed == REDACTED {
        return false;
    }
    if trimmed.starts_with("<?") || trimmed.starts_with("<!") {
        return true;
    }
    if trimmed.starts_with('<') {
        if let Some(first_end) = trimmed.find('>') {
            let first_tag = trimmed.get(1..first_end).unwrap_or_default();
            let is_angle_url = !first_tag.contains(char::is_whitespace) && first_tag.contains("://");
            if !is_angle_url
                && !is_redaction_placeholder_tag(first_tag)
                && first_tag.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            {
                return true;
            }
        }
    }
    for (idx, _) in trimmed.match_indices('<') {
        let rest = trimmed.get(idx + 1..).unwrap_or_default();
        let rb = rest.as_bytes();
        if rb.first() == Some(&b'/') && rb.get(1).is_some_and(u8::is_ascii_alphabetic) && rest.contains('>') {
            return true;
        }
        if rb.first().is_some_and(u8::is_ascii_alphabetic) {
            if let Some(end) = rest.find('>') {
                let inside = rest.get(..end).unwrap_or_default();
                if !is_redaction_placeholder_tag(inside) && inside.contains('=') && inside.contains(char::is_whitespace)
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Scrub a body or field payload.
///
/// Only formats with dedicated field-level scrubbers (`multipart/*`, `*json*`, and
/// `application/x-www-form-urlencoded`) retain non-secret fields; any other explicit MIME type
/// (XML, HTML, YAML, GraphQL, scripts, plain text, binary) and any unrecognized top-level HTTP
/// body (`strict_body == true`) fails closed to `<redacted>`.
fn scrub_body_text_depth(text: &str, mime_type: &str, depth: usize, strict_body: bool) -> String {
    if depth >= 4 {
        return REDACTED.to_string();
    }
    let lower_mime = mime_type.to_ascii_lowercase();
    let essence = lower_mime.split(';').next().unwrap_or_default().trim();
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() || trimmed == REDACTED {
        return text.to_string();
    }
    if essence.starts_with("multipart/") {
        let boundary = extract_mime_boundary(mime_type).or_else(|| infer_multipart_boundary(trimmed));
        return boundary
            .and_then(|b| scrub_multipart_body(text, &b, depth))
            .unwrap_or_else(|| REDACTED.to_string());
    }
    if essence.is_empty() && trimmed.starts_with("--") && text.to_ascii_lowercase().contains("content-disposition:") {
        return infer_multipart_boundary(trimmed)
            .and_then(|b| scrub_multipart_body(text, &b, depth))
            .unwrap_or_else(|| REDACTED.to_string());
    }
    if essence.contains("json") || (essence.is_empty() && trimmed.starts_with(['{', '['])) {
        return scrub_json_body(trimmed, depth);
    }
    if essence.is_empty() && trimmed.starts_with('"') {
        if let Ok(inner) = serde_json::from_str::<String>(trimmed) {
            let scrubbed = scrub_body_text_depth(&inner, "", depth + 1, strict_body);
            return serde_json::to_string(&scrubbed).unwrap_or_else(|_| REDACTED.to_string());
        }
        if looks_like_truncated_json_string(trimmed) {
            return REDACTED.to_string();
        }
    }
    if essence == "application/x-www-form-urlencoded" {
        return scrub_query_pairs_str(text, None);
    }
    if !essence.is_empty() || strict_body || looks_like_markup(trimmed) {
        return REDACTED.to_string();
    }
    scrub_free_text(text)
}

fn split_semicolon_params(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
        } else if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == ';' && !in_quotes {
            if let Some(seg) = s.get(start..idx) {
                parts.push(seg);
            }
            start = idx + 1;
        }
    }
    if let Some(seg) = s.get(start..) {
        parts.push(seg);
    }
    parts
}

fn unquote_mime_param(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .unwrap_or(trimmed)
        .to_string()
}

fn extract_mime_boundary(mime_type: &str) -> Option<String> {
    for part in split_semicolon_params(mime_type).into_iter().skip(1) {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let cleaned = unquote_mime_param(v);
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
            }
        }
    }
    None
}

fn infer_multipart_boundary(text: &str) -> Option<String> {
    let first = text.lines().next()?.trim_end_matches('\r').trim();
    let candidate = first.strip_prefix("--")?;
    if candidate.is_empty() || candidate.ends_with("--") || candidate.chars().any(char::is_whitespace) {
        return None;
    }
    Some(candidate.to_string())
}

fn extract_disposition_field_names(header_val: &str) -> Vec<String> {
    let mut names = Vec::new();
    for param in split_semicolon_params(header_val) {
        let Some((k, v)) = param.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        if key == "name" {
            let val = unquote_mime_param(v);
            if !val.is_empty() {
                names.push(val);
            }
        } else if key == "name*" {
            let unquoted = unquote_mime_param(v);
            let extracted = unquoted
                .split_once('\'')
                .and_then(|(_, rest)| rest.split_once('\''))
                .map_or(unquoted.as_str(), |(_, encoded)| encoded);
            if !extracted.is_empty() {
                names.push(extracted.to_string());
            }
        }
    }
    names
}

fn unfold_mime_headers(header_lines: &[&str]) -> Vec<String> {
    let mut unfolded: Vec<String> = Vec::new();
    for line in header_lines {
        if (line.starts_with(' ') || line.starts_with('\t')) && !unfolded.is_empty() {
            if let Some(last) = unfolded.last_mut() {
                last.push(' ');
                last.push_str(line.trim());
            }
        } else {
            unfolded.push((*line).to_string());
        }
    }
    unfolded
}

struct PartMeta {
    headers: Vec<String>,
    is_secret: bool,
    mime_type: String,
    encoding: Option<String>,
}

fn parse_and_scrub_part_headers(header_lines: &[&str]) -> PartMeta {
    let mut headers = Vec::new();
    let mut is_secret = false;
    let mut mime_type = String::new();
    let mut encoding = None;
    for raw_header in unfold_mime_headers(header_lines) {
        let Some((name, val)) = raw_header.split_once(':') else {
            headers.push(scrub_free_text(&raw_header));
            continue;
        };
        let lower = name.trim().to_ascii_lowercase();
        let trimmed_val = val.trim();
        if lower == "content-disposition" {
            if extract_disposition_field_names(trimmed_val)
                .iter()
                .any(|n| is_secret_param_name(n))
            {
                is_secret = true;
            }
            let scrubbed = scrub_header_value(&lower, trimmed_val);
            headers.push(format!("{}: {scrubbed}", name.trim()));
        } else if lower == "content-type" {
            mime_type = trimmed_val.to_string();
            let scrubbed = scrub_header_value(&lower, trimmed_val);
            headers.push(format!("{}: {scrubbed}", name.trim()));
        } else if lower == "content-transfer-encoding" {
            encoding = Some(trimmed_val.to_ascii_lowercase());
            headers.push(format!("{}: {trimmed_val}", name.trim()));
        } else {
            let scrubbed = scrub_header_value(&lower, trimmed_val);
            headers.push(format!("{}: {scrubbed}", name.trim()));
        }
    }
    PartMeta {
        headers,
        is_secret,
        mime_type,
        encoding,
    }
}

fn drop_transfer_encoding_header(headers: &mut Vec<String>) {
    headers.retain(|h| {
        h.split_once(':')
            .is_none_or(|(n, _)| !n.trim().eq_ignore_ascii_case("content-transfer-encoding"))
    });
}

fn scrub_multipart_part(lines: &[&str], eol: &str, depth: usize) -> String {
    let Some(sep) = lines.iter().position(|l| l.is_empty()) else {
        let meta = parse_and_scrub_part_headers(lines);
        if meta.is_secret {
            return REDACTED.to_string();
        }
        return scrub_free_text(&lines.join(eol));
    };
    let header_lines = lines.get(..sep).unwrap_or_default();
    let body_lines = lines.get(sep + 1..).unwrap_or_default();
    let mut meta = parse_and_scrub_part_headers(header_lines);
    let raw_body = body_lines.join(eol);
    let scrubbed_body = if meta.is_secret {
        drop_transfer_encoding_header(&mut meta.headers);
        if raw_body.trim().is_empty() {
            raw_body
        } else {
            REDACTED.to_string()
        }
    } else {
        match meta.encoding.as_deref() {
            None | Some("7bit" | "8bit" | "binary" | "identity" | "utf-8" | "utf8" | "text") => {
                scrub_body_text_depth(&raw_body, &meta.mime_type, depth + 1, false)
            }
            Some("base64" | "base64url") => {
                drop_transfer_encoding_header(&mut meta.headers);
                match decode_base64_lenient(&raw_body)
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                {
                    Some(decoded) => scrub_body_text_depth(&decoded, &meta.mime_type, depth + 1, false),
                    None => REDACTED.to_string(),
                }
            }
            Some(_) => {
                drop_transfer_encoding_header(&mut meta.headers);
                REDACTED.to_string()
            }
        }
    };
    if meta.headers.is_empty() {
        format!("{eol}{scrubbed_body}")
    } else {
        format!("{}{eol}{eol}{scrubbed_body}", meta.headers.join(eol))
    }
}

fn scrub_multipart_body(text: &str, boundary: &str, depth: usize) -> Option<String> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let open_delim = format!("--{boundary}");
    let close_delim = format!("--{boundary}--");
    let raw_lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();

    let mut out: Vec<String> = Vec::new();
    let mut buf: Vec<&str> = Vec::new();
    let mut in_part = false;
    let mut closed = false;
    let mut saw_delim = false;

    for line in raw_lines {
        if closed {
            out.push(if line.trim().is_empty() {
                line.to_string()
            } else {
                scrub_free_text(line)
            });
            continue;
        }
        let trimmed_end = line.trim_end();
        if trimmed_end == open_delim || trimmed_end == close_delim {
            saw_delim = true;
            if in_part {
                out.push(scrub_multipart_part(&buf, eol, depth));
                buf.clear();
            } else if !buf.is_empty() {
                let preamble = buf.join(eol);
                out.push(if preamble.trim().is_empty() {
                    preamble
                } else {
                    scrub_free_text(&preamble)
                });
                buf.clear();
            }
            out.push(line.to_string());
            if trimmed_end == close_delim {
                in_part = false;
                closed = true;
            } else {
                in_part = true;
            }
        } else {
            buf.push(line);
        }
    }
    if !saw_delim {
        return None;
    }
    if in_part && !buf.is_empty() {
        out.push(scrub_multipart_part(&buf, eol, depth));
    }
    Some(out.join(eol))
}

fn scrub_json_string(s: &str, depth: usize) -> String {
    let trimmed = s.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() || trimmed == REDACTED {
        return s.to_string();
    }
    if depth >= 4 || is_secret_value(trimmed) {
        return REDACTED.to_string();
    }
    if trimmed.starts_with(['{', '[']) {
        return scrub_json_body(trimmed, depth);
    }
    if trimmed.starts_with('"') {
        if let Ok(inner) = serde_json::from_str::<String>(trimmed) {
            let scrubbed = scrub_body_text_depth(&inner, "", depth + 1, false);
            return serde_json::to_string(&scrubbed).unwrap_or_else(|_| REDACTED.to_string());
        }
        if looks_like_truncated_json_string(trimmed) {
            return REDACTED.to_string();
        }
    }
    if trimmed.starts_with("--") && trimmed.to_ascii_lowercase().contains("content-disposition:") {
        return infer_multipart_boundary(trimmed)
            .and_then(|b| scrub_multipart_body(s, &b, depth))
            .unwrap_or_else(|| REDACTED.to_string());
    }
    if looks_like_markup(trimmed) {
        return REDACTED.to_string();
    }
    if is_url_like(trimmed) {
        return scrub_url_string(s, None);
    }
    if trimmed.contains("://") {
        return if trimmed.chars().any(char::is_whitespace) || trimmed.starts_with('<') {
            scrub_free_text(s)
        } else {
            scrub_url_string(s, None)
        };
    }
    if !trimmed.chars().any(char::is_whitespace)
        && trimmed.contains('/')
        && (trimmed.contains('?') || trimmed.contains('#'))
    {
        return scrub_url_string(s, None);
    }
    if contains_encoded_structured_secret(trimmed, depth) {
        return REDACTED.to_string();
    }
    if contains_secret_leak(s).is_some() || (trimmed.contains('=') && has_unredacted_secret_pair(trimmed)) {
        return scrub_free_text(s);
    }
    s.to_string()
}

fn is_kv_descriptor_key(key: &str) -> bool {
    let norm: String = key
        .trim()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    matches!(
        norm.as_str(),
        "name"
            | "key"
            | "field"
            | "fieldname"
            | "param"
            | "paramname"
            | "parameter"
            | "header"
            | "headername"
            | "property"
            | "prop"
            | "attr"
            | "attribute"
            | "id"
            | "var"
            | "variable"
    )
}

fn is_kv_value_key(key: &str) -> bool {
    let norm: String = key
        .trim()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    matches!(
        norm.as_str(),
        "value"
            | "val"
            | "values"
            | "content"
            | "text"
            | "data"
            | "default"
            | "defaultvalue"
            | "raw"
            | "rawvalue"
            | "input"
            | "payload"
            | "current"
            | "currentvalue"
            | "oldvalue"
            | "newvalue"
            | "plain"
            | "plaintext"
    )
}

fn is_secret_pair_label(label: &str) -> bool {
    let trimmed = label.trim();
    if trimmed.is_empty() || trimmed == REDACTED {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("access-control-") {
        return false;
    }
    is_secret_param_name(trimmed) || is_secret_header_name(&lower) || is_secret_query_name(trimmed)
}

fn scrub_json_value_depth(val: &mut Value, depth: usize) {
    if depth >= 4 {
        if !val.is_null() {
            *val = Value::String(REDACTED.to_string());
        }
        return;
    }
    match val {
        Value::Object(map) => {
            let has_secret_label = map
                .iter()
                .any(|(k, v)| is_kv_descriptor_key(k) && v.as_str().is_some_and(is_secret_pair_label));
            let entries = std::mem::take(map);
            for (k, mut v) in entries {
                let scrubbed_k = scrub_json_string(&k, depth);
                if is_secret_param_name(&k)
                    || is_secret_param_name(&scrubbed_k)
                    || (has_secret_label && is_kv_value_key(&k))
                {
                    if !v.is_null() {
                        v = Value::String(REDACTED.to_string());
                    }
                } else {
                    scrub_json_value_depth(&mut v, depth);
                }
                map.insert(scrubbed_k, v);
            }
        }
        Value::Array(items) => {
            if let [first, second] = items.as_mut_slice() {
                if first.as_str().is_some_and(is_secret_pair_label) {
                    scrub_json_value_depth(first, depth);
                    if !second.is_null() {
                        *second = Value::String(REDACTED.to_string());
                    }
                    return;
                }
            }
            for item in items {
                scrub_json_value_depth(item, depth);
            }
        }
        Value::String(s) => {
            *s = scrub_json_string(s, depth);
        }
        _ => {}
    }
}

fn is_url_like(s: &str) -> bool {
    ParsedUrl::parse(s).is_some() || s.starts_with('/')
}

fn scrub_free_text_token(tok: &str) -> String {
    const WRAP: [char; 11] = ['"', '\'', ',', ';', '(', ')', '[', ']', '<', '>', '`'];
    let clean = tok.trim_matches(WRAP);
    if clean.is_empty() {
        return tok.to_string();
    }
    if is_secret_value(clean) {
        return REDACTED.to_string();
    }
    if is_url_like(clean) || (clean.contains('/') && (clean.contains('?') || clean.contains('#'))) {
        let scrubbed = scrub_url_string(clean, None);
        return tok.replacen(clean, &scrubbed, 1);
    }
    if clean.contains('/') {
        let scrubbed = scrub_path_str(clean, None);
        if scrubbed != clean {
            return tok.replacen(clean, &scrubbed, 1);
        }
    }
    if clean.contains('=') && has_unredacted_secret_pair(clean) {
        let scrubbed = scrub_query_pairs_str(clean, None);
        return tok.replacen(clean, &scrubbed, 1);
    }
    if let Some((_, v)) = clean.split_once('=') {
        let v_clean = v.trim_matches(WRAP);
        if is_secret_query_value(v_clean) {
            return tok.replacen(v_clean, REDACTED, 1);
        }
    }
    tok.to_string()
}

fn scrub_free_text(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return text.to_string();
    }
    if is_secret_value(trimmed) {
        return REDACTED.to_string();
    }
    if is_url_like(trimmed) {
        return scrub_url_string(trimmed, None);
    }
    let mut out = Vec::new();
    for line in text.lines() {
        let mut prev_secret_prefix = false;
        let mut words = Vec::new();
        for tok in line.split_whitespace() {
            let clean = tok.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ':'));
            if prev_secret_prefix {
                prev_secret_prefix = false;
                words.push(REDACTED.to_string());
            } else if clean.eq_ignore_ascii_case("bearer")
                || clean.eq_ignore_ascii_case("basic")
                || (tok.trim_end_matches(['"', '\'']).ends_with(':')
                    && !clean.is_empty()
                    && (is_secret_param_name(clean) || is_secret_header_name(&clean.to_ascii_lowercase())))
            {
                prev_secret_prefix = true;
                words.push(tok.to_string());
            } else {
                words.push(scrub_free_text_token(tok));
            }
        }
        out.push(words.join(" "));
    }
    out.join("\n")
}

const SECRET_HEADER_CONTAINS: &[&str] = &[
    "authorization",
    "token",
    "secret",
    "session",
    "apikey",
    "signature",
    "credential",
    "password",
    "passwd",
    "passphrase",
    "passcode",
    "authcode",
    "codeverifier",
    "csrf",
    "xsrf",
    "privatekey",
    "accesskey",
    "signingkey",
    "authkey",
    "clientkey",
    "masterkey",
    "servicekey",
    "appkey",
    "subscriptionkey",
    "functionskey",
    "encryptionkey",
    "bearer",
    "jwt",
];

fn is_secret_header_name(lower: &str) -> bool {
    if lower.starts_with("access-control-") {
        return false;
    }
    let norm: String = lower.chars().filter(char::is_ascii_alphanumeric).collect();
    let norm_no_digits = norm.trim_end_matches(|c: char| c.is_ascii_digit());
    matches!(norm_no_digits, "xkey" | "key")
        || SECRET_HEADER_CONTAINS.iter().any(|needle| norm.contains(needle))
        || lower.split(['-', '_', '.', '[', ']']).any(|seg| {
            let base = seg.trim_end_matches(|c: char| c.is_ascii_digit());
            matches!(
                base,
                "sid" | "auth" | "pwd" | "pass" | "otp" | "totp" | "mfa" | "hmac" | "sig" | "cookie"
            )
        })
}

const SECRET_PARAM_CONTAINS: &[&str] = &[
    "authorization",
    "password",
    "passwd",
    "passphrase",
    "passcode",
    "apikey",
    "secret",
    "token",
    "authcode",
    "codeverifier",
    "sessionid",
    "signature",
    "credential",
    "accesskey",
    "privatekey",
    "signingkey",
    "authkey",
    "clientkey",
    "sessionkey",
    "masterkey",
    "encryptionkey",
    "subscriptionkey",
    "servicekey",
    "appkey",
    "csrf",
    "xsrf",
    "bearer",
    "jwt",
];

const SECRET_PARAM_EXACT: &[&str] = &[
    "auth",
    "code",
    "oauthcode",
    "ssocode",
    "logincode",
    "oauthverifier",
    "otp",
    "totp",
    "otpcode",
    "mfacode",
    "verificationcode",
    "verifycode",
    "recoverycode",
    "backupcode",
    "invitecode",
    "resetcode",
    "activationcode",
    "confirmationcode",
    "assertion",
    "clientassertion",
    "samlresponse",
    "samlrequest",
    "samlart",
    "key",
    "xkey",
    "pwd",
    "pass",
    "passconfirm",
    "passconfirmation",
    "confirmpass",
    "userpass",
    "oldpass",
    "newpass",
    "repeatpass",
    "session",
    "sid",
    "cookie",
    "setcookie",
    "sig",
    "hmac",
    "googleaccessid",
    "keypairid",
];

fn matches_simple_secret_param_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed
            .get(..15)
            .is_some_and(|pfx| pfx.eq_ignore_ascii_case("access-control-"))
    {
        return false;
    }
    let norm: String = trimmed
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let norm_no_digits = norm.trim_end_matches(|c: char| c.is_ascii_digit());
    SECRET_PARAM_EXACT.contains(&norm.as_str())
        || SECRET_PARAM_EXACT.contains(&norm_no_digits)
        || SECRET_PARAM_CONTAINS.iter().any(|needle| norm.contains(needle))
        || trimmed.split(['-', '_', '.', ' ']).any(|seg| {
            let base = seg.trim_end_matches(|c: char| c.is_ascii_digit());
            base.eq_ignore_ascii_case("pwd")
                || base.eq_ignore_ascii_case("otp")
                || base.eq_ignore_ascii_case("totp")
                || base.eq_ignore_ascii_case("hmac")
                || base.eq_ignore_ascii_case("sid")
                || base.eq_ignore_ascii_case("mfa")
                || base.eq_ignore_ascii_case("session")
        })
        || trimmed.rsplit(['-', '_', '.', ' ']).next().is_some_and(|seg| {
            seg.trim_end_matches(|c: char| c.is_ascii_digit())
                .eq_ignore_ascii_case("sig")
        })
}

fn matches_secret_param_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    if matches_simple_secret_param_name(trimmed) {
        return true;
    }
    trimmed.contains(['[', ']', '.', ':', '/'])
        && trimmed
            .split(['[', ']', '.', ':', '/'])
            .any(|part| !part.is_empty() && matches_simple_secret_param_name(part))
}

/// Whether a query parameter or JSON field name indicates a secret/credential (handling percent-encoding).
pub(crate) fn is_secret_param_name(name: &str) -> bool {
    if matches_secret_param_name(name) {
        return true;
    }
    (name.contains('%') || name.contains('+')) && matches_secret_param_name(&percent_decode_query(name))
}

/// Whether a string value matches known secret/token value patterns (excluding `<redacted>`).
pub(crate) fn is_secret_value(val: &str) -> bool {
    let s = val.trim();
    if s.is_empty() || s == REDACTED {
        return false;
    }
    if detect_secret_pattern(s).is_some() {
        return true;
    }
    (s.contains('%') || s.contains('+')) && detect_secret_pattern(&percent_decode_query(s)).is_some()
}

/// Whether a `(name, value)` query parameter should be omitted from performance-only HAR entries.
pub(crate) fn is_secret_or_redacted_pair(name: &str, value: &str) -> bool {
    let name_trimmed = name.trim();
    let val_trimmed = value.trim();
    name_trimmed == REDACTED
        || val_trimmed == REDACTED
        || is_secret_query_name(name_trimmed)
        || is_secret_param_name(name_trimmed)
        || is_secret_query_value(val_trimmed)
}

fn is_secret_query_name(name: &str) -> bool {
    is_secret_query_name_depth(name, 0)
}

fn is_secret_query_name_depth(name: &str, depth: usize) -> bool {
    let s = name.trim();
    if s.is_empty() || s == REDACTED {
        return false;
    }
    if depth >= 4 {
        return true;
    }
    if looks_like_markup(s) || is_secret_query_value_depth(s, depth) {
        return true;
    }
    if s.split([':', ' ', '\t']).any(is_secret_value) {
        return true;
    }
    if s.contains('%') || s.contains('+') {
        let decoded = percent_decode_query(s);
        if decoded != s && decoded.split([':', ' ', '\t']).any(is_secret_value) {
            return true;
        }
    }
    false
}

fn json_value_is_unredacted(v: &Value, cookie_header: Option<&str>) -> bool {
    if v.is_null() {
        return false;
    }
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if t.is_empty() || t == REDACTED {
            return false;
        }
        if let Some(cookie_kind) = cookie_header {
            return detect_cookie_value_leak(cookie_kind, s).is_some();
        }
        return true;
    }
    true
}

fn cookie_header_kind(label: &str) -> Option<String> {
    let lower = label.trim().to_ascii_lowercase();
    (lower == "cookie" || lower == "set-cookie").then_some(lower)
}

fn object_secret_pair_info(map: &serde_json::Map<String, Value>) -> (bool, Option<String>) {
    let secret_label = map.iter().find_map(|(k, v)| {
        is_kv_descriptor_key(k)
            .then(|| v.as_str())
            .flatten()
            .filter(|s| is_secret_pair_label(s))
    });
    let cookie_header = secret_label.and_then(cookie_header_kind);
    (secret_label.is_some(), cookie_header)
}

fn detect_json_value_pair_leak(val: &Value) -> Option<&'static str> {
    match val {
        Value::Object(map) => {
            let (has_secret_label, cookie_header) = object_secret_pair_info(map);
            for (k, v) in map {
                if let Some(kind) = detect_url_secret_leak(k).or_else(|| detect_secret_pattern(k)) {
                    return Some(kind);
                }
                if is_secret_param_name(k) && json_value_is_unredacted(v, None) {
                    return Some("json-secret-field");
                }
                if has_secret_label && is_kv_value_key(k) && json_value_is_unredacted(v, cookie_header.as_deref()) {
                    return Some(if cookie_header.is_some() {
                        "cookie-header"
                    } else {
                        "json-secret-field"
                    });
                }
                if let Some(kind) = detect_json_value_pair_leak(v) {
                    return Some(kind);
                }
            }
            None
        }
        Value::Array(items) => {
            if let [first, second] = items.as_slice() {
                if let Some(label) = first.as_str().filter(|s| is_secret_pair_label(s)) {
                    if let Some(kind) = detect_url_secret_leak(label).or_else(|| detect_secret_pattern(label)) {
                        return Some(kind);
                    }
                    let cookie_header = cookie_header_kind(label);
                    if json_value_is_unredacted(second, cookie_header.as_deref()) {
                        return Some(if cookie_header.is_some() {
                            "cookie-header"
                        } else if is_secret_header_name(&label.trim().to_ascii_lowercase()) {
                            "secret-header"
                        } else {
                            "json-secret-field"
                        });
                    }
                }
            }
            items.iter().find_map(detect_json_value_pair_leak)
        }
        Value::String(s) => detect_url_secret_leak(s).or_else(|| detect_secret_pattern(s)),
        _ => None,
    }
}

fn json_value_has_secret(val: &Value, depth: usize) -> bool {
    if depth >= 4 {
        return true;
    }
    match val {
        Value::Object(map) => {
            let (has_secret_label, cookie_header) = object_secret_pair_info(map);
            map.iter().any(|(k, v)| {
                if is_secret_query_value_depth(k, depth + 1) {
                    return true;
                }
                if is_secret_param_name(k) {
                    json_value_is_unredacted(v, None)
                } else if has_secret_label && is_kv_value_key(k) {
                    json_value_is_unredacted(v, cookie_header.as_deref())
                } else {
                    json_value_has_secret(v, depth)
                }
            })
        }
        Value::Array(items) => {
            if let [first, second] = items.as_slice() {
                if let Some(label) = first.as_str().filter(|s| is_secret_pair_label(s)) {
                    let cookie_header = cookie_header_kind(label);
                    if is_secret_query_value_depth(label, depth + 1)
                        || json_value_is_unredacted(second, cookie_header.as_deref())
                    {
                        return true;
                    }
                }
            }
            items.iter().any(|item| json_value_has_secret(item, depth))
        }
        Value::String(s) => is_secret_query_value_depth(s, depth + 1),
        _ => false,
    }
}

fn candidate_has_structured_secret(s: &str, depth: usize) -> bool {
    let trimmed = s.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() || trimmed == REDACTED {
        return false;
    }
    if depth >= 4 {
        return true;
    }
    if trimmed.starts_with(['{', '[']) {
        return match serde_json::from_str::<Value>(trimmed) {
            Ok(val) => json_value_has_secret(&val, depth + 1),
            Err(_) => true,
        };
    }
    if trimmed.starts_with('"') {
        return match serde_json::from_str::<String>(trimmed) {
            Ok(inner) => is_secret_query_value_depth(&inner, depth + 1),
            Err(_) => looks_like_truncated_json_string(trimmed),
        };
    }
    looks_like_markup(trimmed)
}

fn contains_encoded_structured_secret(s: &str, depth: usize) -> bool {
    if !s.contains('%') && !s.contains('+') {
        return false;
    }
    let decoded = percent_decode_query(s);
    decoded != s && candidate_has_structured_secret(&decoded, depth)
}

fn contains_structured_path_secret(seg: &str) -> bool {
    let s = seg.trim();
    if candidate_has_structured_secret(s, 0) {
        return true;
    }
    if s.contains('%') {
        let decoded = percent_decode_path(s);
        if decoded != s && candidate_has_structured_secret(&decoded, 0) {
            return true;
        }
    }
    false
}

fn looks_like_nested_kv(s: &str) -> bool {
    s.split_once('=')
        .is_some_and(|(k, v)| !k.is_empty() && !v.is_empty() && v != "=")
}

fn is_secret_query_value(val: &str) -> bool {
    is_secret_query_value_depth(val, 0)
}

fn is_secret_query_value_depth(val: &str, depth: usize) -> bool {
    let s = val.trim();
    if s.is_empty() || s == REDACTED {
        return false;
    }
    if depth >= 4 {
        return true;
    }
    if is_secret_value(s) || contains_nested_url_secret(s) || candidate_has_structured_secret(s, depth) {
        return true;
    }
    if looks_like_nested_kv(s) && has_unredacted_secret_pair_depth(s, depth + 1) {
        return true;
    }
    if s.contains('%') || s.contains('+') {
        let decoded = percent_decode_query(s);
        if decoded != s
            && (candidate_has_structured_secret(&decoded, depth)
                || (looks_like_nested_kv(&decoded) && has_unredacted_secret_pair_depth(&decoded, depth + 1)))
        {
            return true;
        }
    }
    false
}

fn contains_nested_url_secret(val: &str) -> bool {
    let s = val.trim();
    if s.is_empty() || s == REDACTED {
        return false;
    }
    if detect_url_secret_leak(s).is_some() {
        return true;
    }
    if s.contains('%') {
        let decoded = percent_decode_query(s);
        if decoded != s && detect_url_secret_leak(&decoded).is_some() {
            return true;
        }
    }
    false
}

fn has_unredacted_secret_pair(raw: &str) -> bool {
    has_unredacted_secret_pair_depth(raw, 0)
}

fn has_unredacted_secret_pair_depth(raw: &str, depth: usize) -> bool {
    if depth >= 4 {
        return false;
    }
    parse_query_pairs(raw).into_iter().any(|(k, v)| {
        if is_secret_query_name_depth(&k, depth + 1) {
            return true;
        }
        let val = v.trim();
        !val.is_empty() && val != REDACTED && (is_secret_param_name(&k) || is_secret_query_value_depth(val, depth + 1))
    })
}

fn detect_path_token_secret(seg: &str) -> Option<&'static str> {
    let s = seg.trim();
    if s.is_empty() || s == REDACTED {
        return None;
    }
    if let Some(kind) = detect_secret_pattern(s) {
        return Some(kind);
    }
    if s.contains('%') {
        let decoded = percent_decode_path(s);
        if decoded != s {
            if let Some(kind) = detect_secret_pattern(&decoded) {
                return Some(kind);
            }
        }
    }
    if !s.starts_with("eyJ") {
        if let Some((stem, _)) = s.rsplit_once('.') {
            if let Some(kind) = detect_secret_pattern(stem) {
                return Some(kind);
            }
            if stem.contains('%') {
                let decoded = percent_decode_path(stem);
                if decoded != stem {
                    if let Some(kind) = detect_secret_pattern(&decoded) {
                        return Some(kind);
                    }
                }
            }
        }
    }
    None
}

fn detect_path_subpart_secret(part: &str) -> Option<&'static str> {
    if part.is_empty() || part == REDACTED {
        return None;
    }
    if part.contains('=') && has_unredacted_secret_pair(part) {
        return Some("secret-url-param");
    }
    if let Some(kind) = detect_path_token_secret(part) {
        return Some(kind);
    }
    if contains_structured_path_secret(part) {
        return Some("secret-url-param");
    }
    if part.contains(':') {
        for sub in part.split(':') {
            if let Some(kind) = detect_path_token_secret(sub) {
                return Some(kind);
            }
        }
    }
    None
}

fn detect_path_secret_leak(path: &str) -> Option<&'static str> {
    for seg in path.split('/') {
        if seg.is_empty() || seg == REDACTED {
            continue;
        }
        for part in seg.split(';') {
            if let Some(kind) = detect_path_subpart_secret(part) {
                return Some(kind);
            }
        }
    }
    None
}

fn detect_fragment_secret_leak(frag: &str, depth: usize) -> Option<&'static str> {
    if frag.is_empty() || frag == REDACTED {
        return None;
    }
    if depth >= 4 || is_secret_value(frag) {
        return Some("secret-url-param");
    }
    if frag.contains("://") || frag.starts_with('/') || frag.contains('?') || frag.contains('#') {
        if let Some(kind) = detect_url_secret_leak_depth(frag, depth + 1) {
            return Some(kind);
        }
        return detect_relative_url_secret_leak(frag, depth + 1);
    }
    if frag.contains('=') && has_unredacted_secret_pair(frag) {
        return Some("secret-url-param");
    }
    if is_secret_query_value(frag) {
        return Some("secret-url-param");
    }
    if frag.contains('/') {
        return detect_path_secret_leak(frag);
    }
    None
}

fn detect_relative_url_secret_leak(raw: &str, depth: usize) -> Option<&'static str> {
    let (before_frag, frag) = match raw.split_once('#') {
        Some((a, b)) => (a, Some(b)),
        None => (raw, None),
    };
    let (path, query) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before_frag, None),
    };
    if path.contains('/') {
        if let Some(kind) = detect_path_secret_leak(path) {
            return Some(kind);
        }
    }
    if query.is_some_and(has_unredacted_secret_pair) {
        return Some("secret-url-param");
    }
    frag.and_then(|f| detect_fragment_secret_leak(f, depth + 1))
}

fn detect_url_secret_leak(raw: &str) -> Option<&'static str> {
    detect_url_secret_leak_depth(raw, 0)
}

fn detect_url_secret_leak_depth(raw: &str, depth: usize) -> Option<&'static str> {
    if depth >= 4 {
        return Some("secret-url-param");
    }
    let candidate = raw.strip_prefix('<').and_then(|s| s.strip_suffix('>')).unwrap_or(raw);
    let candidate = candidate
        .strip_prefix("url=")
        .or_else(|| candidate.strip_prefix("URL="))
        .unwrap_or(candidate)
        .trim_matches(|c: char| matches!(c, '"' | '\''));
    if let Some(parsed) = ParsedUrl::parse(candidate) {
        if let Some((userinfo, _)) = parsed.authority.rsplit_once('@') {
            if !userinfo.is_empty() && userinfo != REDACTED {
                return Some("url-userinfo");
            }
        }
        if let Some(kind) = detect_path_secret_leak(&parsed.path) {
            return Some(kind);
        }
        if parsed.query.as_deref().is_some_and(has_unredacted_secret_pair) {
            return Some("secret-url-param");
        }
        return parsed
            .fragment
            .as_deref()
            .and_then(|f| detect_fragment_secret_leak(f, depth + 1));
    }
    if candidate.starts_with('/') {
        return detect_relative_url_secret_leak(candidate, depth);
    }
    if let Some(frag) = candidate.strip_prefix('#') {
        return detect_fragment_secret_leak(frag, depth + 1);
    }
    None
}

fn detect_word_secret_leak(word: &str) -> Option<&'static str> {
    let word = word.strip_prefix('<').and_then(|s| s.strip_suffix('>')).unwrap_or(word);
    if word.is_empty() || word == REDACTED {
        return None;
    }
    if let Some(kind) = detect_secret_pattern(word)
        .or_else(|| detect_url_secret_leak(word))
        .or_else(|| detect_relative_url_secret_leak(word, 0))
    {
        return Some(kind);
    }
    let before_frag = word.split_once('#').map_or(word, |(a, _)| a);
    if !before_frag.contains('?') && !before_frag.contains("://") && before_frag.contains('=') {
        if !before_frag.starts_with('-') && has_unredacted_secret_pair(before_frag) {
            return Some("secret-url-param");
        }
        if let Some((_, val)) = before_frag.split_once('=') {
            if let Some(kind) = detect_path_token_secret(val) {
                return Some(kind);
            }
        }
    }
    None
}

fn take_json_string(s: &str) -> Option<(String, &str)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1usize;
    let mut escaped = false;
    while let Some(&b) = bytes.get(i) {
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            let literal = s.get(..=i)?;
            let decoded: String = serde_json::from_str(literal).ok()?;
            let rest = s.get(i + 1..)?;
            return Some((decoded, rest));
        }
        i += 1;
    }
    None
}

fn detect_cookie_value_leak(header_lower: &str, value: &str) -> Option<&'static str> {
    if header_lower == "set-cookie" {
        for cookie in split_set_cookie_values(value) {
            let mut parts = cookie.split(';');
            if let Some(first) = parts.next() {
                let first = first.trim();
                if let Some((_, val)) = first.split_once('=') {
                    let v = val.trim();
                    if !v.is_empty() && v != REDACTED {
                        return Some("cookie-header");
                    }
                } else if !first.is_empty() && first != REDACTED {
                    return Some("cookie-header");
                }
            }
            for attr in parts {
                if let Some((k, v)) = attr.trim().split_once('=') {
                    let kl = k.trim().to_ascii_lowercase();
                    let vt = v.trim();
                    if !matches!(
                        kl.as_str(),
                        "samesite" | "max-age" | "expires" | "domain" | "path" | "priority"
                    ) && !vt.is_empty()
                        && vt != REDACTED
                    {
                        return Some("cookie-header");
                    }
                }
            }
        }
        return None;
    }
    if header_lower == "cookie" {
        for part in value.split([';', '\r', '\n']) {
            let trimmed = part.trim();
            if trimmed.is_empty() || trimmed == REDACTED {
                continue;
            }
            if let Some((_, val)) = trimmed.split_once('=') {
                let v = val.trim();
                if !v.is_empty() && v != REDACTED {
                    return Some("cookie-header");
                }
            } else {
                return Some("cookie-header");
            }
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HarJsonSection {
    Other,
    QueryOrParams,
    Cookies,
}

fn check_har_name_value_leak(section: HarJsonSection, name: &str, value: &str) -> Option<&'static str> {
    if section == HarJsonSection::QueryOrParams && is_secret_query_name(name) {
        return Some("secret-url-param");
    }
    let val = value.trim();
    if val.is_empty() || val == REDACTED {
        return None;
    }
    let lower = name.trim().to_ascii_lowercase();
    if lower == "set-cookie" || lower == "cookie" {
        return detect_cookie_value_leak(&lower, value);
    }
    match section {
        HarJsonSection::QueryOrParams => {
            if is_secret_param_name(name) || is_secret_header_name(&lower) || is_secret_query_value(val) {
                Some("secret-url-param")
            } else {
                None
            }
        }
        HarJsonSection::Cookies => Some("cookie-header"),
        HarJsonSection::Other => {
            if is_secret_header_name(&lower) {
                Some("secret-header")
            } else if !lower.starts_with("access-control-") && is_secret_param_name(name) {
                Some("json-secret-field")
            } else {
                None
            }
        }
    }
}

fn parse_adjacent_json_field(after_first_val: &str, expected_key: &str) -> Option<String> {
    let after_comma = after_first_val.trim_start().strip_prefix(',')?;
    let (next_key, after_next_key) = take_json_string(after_comma.trim_start())?;
    if next_key != expected_key {
        return None;
    }
    let after_colon = after_next_key.trim_start().strip_prefix(':')?;
    let (val, _) = take_json_string(after_colon.trim_start())?;
    Some(val)
}

fn detect_secret_header_line_leak(text: &str) -> Option<&'static str> {
    if !text.contains(':') {
        return None;
    }
    for line in text.lines() {
        if let Some((hname, hval)) = line.trim().split_once(':') {
            let hname_trim = hname.trim();
            let lower = hname_trim.to_ascii_lowercase();
            let val_trim = hval.trim();
            if lower == "set-cookie" || lower == "cookie" {
                if let Some(kind) = detect_cookie_value_leak(&lower, val_trim) {
                    return Some(kind);
                }
            } else if is_rfc6265_cookie_name(hname_trim)
                && is_secret_header_name(&lower)
                && !val_trim.is_empty()
                && val_trim != REDACTED
            {
                return Some("secret-header");
            }
        }
    }
    None
}

fn check_har_json_pair_field(section: HarJsonSection, key: &str, val_start: &str) -> Option<&'static str> {
    match key {
        "name" => {
            let (name, after_name) = take_json_string(val_start)?;
            let value = parse_adjacent_json_field(after_name, "value")?;
            check_har_name_value_leak(section, &name, &value)
        }
        "value" => {
            let (value, after_val) = take_json_string(val_start)?;
            let name = parse_adjacent_json_field(after_val, "name")?;
            check_har_name_value_leak(section, &name, &value)
        }
        _ => None,
    }
}

fn check_json_secret_field(key: &str, val_start: &str) -> Option<&'static str> {
    if !is_secret_param_name(key) || val_start.starts_with("null") {
        return None;
    }
    if let Some((val, _)) = take_json_string(val_start) {
        let trimmed = val.trim();
        return (!trimmed.is_empty() && trimmed != REDACTED).then_some("json-secret-field");
    }
    if let Some(rest) = val_start.strip_prefix('"') {
        let inner = rest.trim_start();
        return (!inner.is_empty() && !inner.starts_with(REDACTED)).then_some("json-secret-field");
    }
    (!val_start.is_empty()).then_some("json-secret-field")
}

fn check_embedded_json_string_leak(val_start: &str, depth: usize) -> Option<&'static str> {
    if depth >= 3 {
        return None;
    }
    let (decoded, _) = take_json_string(val_start)?;
    let trimmed = decoded.trim_start();
    if trimmed.starts_with(['{', '[', '"']) {
        return detect_har_json_and_cookie_leak_depth(trimmed, depth + 1);
    }
    if trimmed.contains('<') {
        return detect_markup_secret_leak(trimmed);
    }
    None
}

fn detect_fenced_json_pair_leak(text: &str) -> Option<&'static str> {
    let mut rest = text;
    while let Some(start) = rest.find("```json") {
        let after_fence = rest.get(start + 7..)?;
        let body_start = after_fence.find('\n').map_or(0, |n| n + 1);
        let after_header = after_fence.get(body_start..)?;
        let Some(end) = after_header.find("```") else {
            break;
        };
        let block = after_header.get(..end).unwrap_or_default().trim();
        if let Ok(val) = serde_json::from_str::<Value>(block) {
            if let Some(kind) = detect_json_value_pair_leak(&val) {
                return Some(kind);
            }
        }
        rest = after_header.get(end + 3..).unwrap_or_default();
    }
    None
}

fn detect_har_json_and_cookie_leak(text: &str) -> Option<&'static str> {
    detect_har_json_and_cookie_leak_depth(text, 0)
}

fn detect_har_json_and_cookie_leak_depth(text: &str, depth: usize) -> Option<&'static str> {
    if let Some(kind) = detect_secret_header_line_leak(text) {
        return Some(kind);
    }
    let trimmed = text.trim();
    if depth < 3 && trimmed.starts_with('"') {
        if let Ok(inner) = serde_json::from_str::<String>(trimmed) {
            if let Some(kind) = detect_har_json_and_cookie_leak_depth(&inner, depth + 1) {
                return Some(kind);
            }
        }
    }
    if text.contains('"') {
        let mut section = HarJsonSection::Other;
        let mut i = 0usize;
        while let Some(slice) = text.get(i..) {
            let Some(rel) = slice.find(['"', ']']) else {
                break;
            };
            let pos = i + rel;
            let Some(rest) = text.get(pos..) else {
                break;
            };
            if rest.starts_with(']') {
                section = HarJsonSection::Other;
                i = pos + 1;
                continue;
            }
            let Some((key, after_key)) = take_json_string(rest) else {
                i = pos + 1;
                continue;
            };
            let consumed = rest.len().saturating_sub(after_key.len());
            let Some(after_colon) = after_key.trim_start().strip_prefix(':') else {
                i = pos + consumed.max(1);
                continue;
            };
            let val_start = after_colon.trim_start();
            if val_start.starts_with('[') {
                section = match key.as_str() {
                    "queryString" | "params" => HarJsonSection::QueryOrParams,
                    "cookies" => HarJsonSection::Cookies,
                    _ => HarJsonSection::Other,
                };
            } else if let Some(kind) = check_har_json_pair_field(section, &key, val_start)
                .or_else(|| check_json_secret_field(&key, val_start))
                .or_else(|| check_embedded_json_string_leak(val_start, depth))
            {
                return Some(kind);
            }
            i = pos + consumed.max(1);
        }
    }
    detect_parsed_json_pair_leak(text, trimmed, depth)
}

fn detect_parsed_json_pair_leak(text: &str, trimmed: &str, depth: usize) -> Option<&'static str> {
    if depth == 0 && text.contains("```json") {
        if let Some(kind) = detect_fenced_json_pair_leak(text) {
            return Some(kind);
        }
    }
    if depth < 3 && trimmed.starts_with(['{', '[']) {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if let Some(kind) = detect_json_value_pair_leak(&val) {
                return Some(kind);
            }
        }
    }
    None
}

fn parse_markup_attrs(attrs_src: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = attrs_src.trim();
    while !rest.is_empty() {
        let Some((lhs, after_eq)) = rest.split_once('=') else {
            break;
        };
        let key = lhs.split_whitespace().last().unwrap_or_default().trim();
        let after_eq = after_eq.trim_start();
        let (val, tail) = if let Some(q) = after_eq.chars().next().filter(|c| matches!(c, '"' | '\'')) {
            let inner = after_eq.get(1..).unwrap_or_default();
            match inner.find(q) {
                Some(end) => (
                    inner.get(..end).unwrap_or_default(),
                    inner.get(end + 1..).unwrap_or_default(),
                ),
                None => (inner, ""),
            }
        } else {
            match after_eq.find(char::is_whitespace) {
                Some(end) => (
                    after_eq.get(..end).unwrap_or_default(),
                    after_eq.get(end..).unwrap_or_default(),
                ),
                None => (after_eq, ""),
            }
        };
        if !key.is_empty() {
            out.push((key.to_string(), val.to_string()));
        }
        rest = tail.trim_start();
    }
    out
}

fn detect_markup_tag_leak(tag_body: &str, after_tag: &str) -> Option<&'static str> {
    let mut parts = tag_body.splitn(2, char::is_whitespace);
    let raw_name = parts.next().unwrap_or_default().trim_end_matches('/');
    let local_name = raw_name.rsplit_once(':').map_or(raw_name, |(_, l)| l);
    if !raw_name.is_empty() && is_secret_param_name(local_name) && !tag_body.trim_end().ends_with('/') {
        let close_tag = format!("</{raw_name}");
        if let Some(close_idx) = after_tag.to_ascii_lowercase().find(&close_tag.to_ascii_lowercase()) {
            let inner = after_tag.get(..close_idx).unwrap_or_default().trim();
            if !inner.is_empty() && inner != REDACTED && !inner.starts_with('<') {
                return Some("xml-secret-field");
            }
        }
    }
    let attrs_src = parts.next().unwrap_or_default().trim_end_matches('/');
    if attrs_src.is_empty() || !attrs_src.contains('=') {
        return None;
    }
    let attrs = parse_markup_attrs(attrs_src);
    let mut has_secret_name = false;
    let mut has_unredacted_val = false;
    for (k, v) in &attrs {
        let kl = k.to_ascii_lowercase();
        let vt = v.trim();
        if is_secret_param_name(k) && !vt.is_empty() && vt != REDACTED {
            return Some("markup-secret-attr");
        }
        if matches!(kl.as_str(), "name" | "id") && is_secret_param_name(vt) {
            has_secret_name = true;
        }
        if matches!(kl.as_str(), "value" | "content") && !vt.is_empty() && vt != REDACTED {
            has_unredacted_val = true;
        }
    }
    (has_secret_name && has_unredacted_val).then_some("html-secret-field")
}

fn detect_markup_secret_leak(text: &str) -> Option<&'static str> {
    if !text.contains('<') {
        return None;
    }
    let mut pos = 0usize;
    while let Some(rel) = text.get(pos..).and_then(|s| s.find('<')) {
        let open = pos + rel;
        let rest = text.get(open + 1..)?;
        if rest.starts_with("!--") {
            let skip = rest.find("-->").map_or(rest.len(), |i| i + 3);
            pos = open + 1 + skip;
            continue;
        }
        let Some(close_rel) = rest.find('>') else {
            break;
        };
        let tag_body = rest.get(..close_rel).unwrap_or_default().trim();
        let after_tag = rest.get(close_rel + 1..).unwrap_or_default();
        if tag_body.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) {
            if let Some(kind) = detect_markup_tag_leak(tag_body, after_tag) {
                return Some(kind);
            }
        }
        pos = open + 1 + close_rel + 1;
    }
    None
}

fn unescape_json_escapes(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') | None => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn detect_raw_multipart_secret_leak(raw: &str) -> Option<&'static str> {
    let mut secret_part = false;
    let mut in_body = false;
    for line in raw.lines() {
        let trimmed = line.trim_end_matches('\r').trim();
        let unquoted = trimmed.trim_end_matches(['"', ',']);
        if unquoted.starts_with("--") && unquoted.len() > 2 && !unquoted.chars().any(char::is_whitespace) {
            secret_part = false;
            in_body = false;
            continue;
        }
        if !in_body {
            if trimmed.is_empty() {
                if secret_part {
                    in_body = true;
                }
            } else if let Some((hname, hval)) = trimmed.split_once(':') {
                if hname.trim().eq_ignore_ascii_case("content-disposition")
                    && extract_disposition_field_names(hval)
                        .iter()
                        .any(|n| is_secret_param_name(n))
                {
                    secret_part = true;
                }
            }
        } else if secret_part {
            let val = trimmed.trim_matches(['"', ',']).trim();
            if !val.is_empty() && val != REDACTED {
                return Some("multipart-secret-field");
            }
        }
    }
    None
}

fn detect_multipart_secret_leak(text: &str) -> Option<&'static str> {
    if !text.contains(':') || !text.to_ascii_lowercase().contains("content-disposition:") {
        return None;
    }
    if let Some(kind) = detect_raw_multipart_secret_leak(text) {
        return Some(kind);
    }
    for line in text.lines() {
        if line.to_ascii_lowercase().contains("content-disposition:") && (line.contains("\\n") || line.contains("\\\""))
        {
            let unescaped = unescape_json_escapes(line);
            if let Some(kind) = detect_raw_multipart_secret_leak(&unescaped) {
                return Some(kind);
            }
        }
    }
    None
}

fn detect_segment_secret_leak(seg: &str) -> Option<&'static str> {
    let trimmed = seg.trim().trim_matches(['[', ']', '\\']);
    if trimmed.is_empty() || trimmed == REDACTED {
        return None;
    }
    if let Some(kind) = detect_word_secret_leak(trimmed) {
        return Some(kind);
    }
    for word in trimmed.split_whitespace() {
        let word = word.trim_matches(['[', ']', '\\']);
        if word == trimmed {
            continue;
        }
        if let Some(kind) = detect_word_secret_leak(word) {
            return Some(kind);
        }
    }
    if trimmed.contains(['[', ']']) {
        for sub in trimmed.split(['[', ']']) {
            let sub = sub.trim().trim_matches('\\');
            if sub.is_empty() || sub == REDACTED {
                continue;
            }
            if let Some(kind) = detect_word_secret_leak(sub) {
                return Some(kind);
            }
        }
    }
    None
}

/// Check if `text` still contains any unredacted secret token pattern or URL secret parameter (`PUBLIC_LEAK` guard).
#[must_use]
pub fn contains_secret_leak(text: &str) -> Option<&'static str> {
    const SEPS: [char; 9] = ['"', '\'', ',', ';', '(', ')', '{', '}', '`'];
    const OUTER: [char; 11] = ['"', '\'', ',', '(', ')', '[', ']', '{', '}', '`', '\\'];
    if let Some(kind) = detect_multipart_secret_leak(text)
        .or_else(|| detect_har_json_and_cookie_leak(text))
        .or_else(|| detect_markup_secret_leak(text))
    {
        return Some(kind);
    }
    for line in text.lines() {
        for raw_word in line.split_whitespace() {
            for part in raw_word.split('"') {
                let trimmed = part.trim_matches(OUTER);
                if let Some(kind) = detect_url_secret_leak(trimmed) {
                    return Some(kind);
                }
            }
        }
        for seg in line.split(SEPS) {
            if let Some(kind) = detect_segment_secret_leak(seg) {
                return Some(kind);
            }
        }
    }
    None
}

fn detect_secret_pattern(s: &str) -> Option<&'static str> {
    if s.starts_with("ghp_")
        || s.starts_with("gho_")
        || s.starts_with("ghu_")
        || s.starts_with("ghs_")
        || s.starts_with("ghr_")
        || s.starts_with("github_pat_")
    {
        return Some("github-token");
    }
    if s.starts_with("sk-") && s.len() >= 16 {
        return Some("api-secret-key");
    }
    if (s.starts_with("sk_live_") || s.starts_with("sk_test_") || s.starts_with("rk_live_")) && s.len() >= 16 {
        return Some("stripe-key");
    }
    if (s.starts_with("AKIA") || s.starts_with("ASIA")) && s.len() >= 16 && s.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return Some("aws-access-key");
    }
    if s.starts_with("AIza") && s.len() >= 20 {
        return Some("google-api-key");
    }
    if (s.starts_with("xoxb-") || s.starts_with("xoxp-") || s.starts_with("xoxs-")) && s.len() >= 16 {
        return Some("slack-token");
    }
    if is_jwt(s) {
        return Some("jwt");
    }
    if let Some((scheme, rest)) = s.split_once(' ') {
        if scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("basic") {
            let tok = rest.trim();
            if !tok.is_empty() && !tok.starts_with(REDACTED) {
                return Some("auth-scheme-token");
            }
        }
    }
    None
}

fn is_jwt(s: &str) -> bool {
    if !s.starts_with("eyJ") {
        return false;
    }
    let mut parts = s.split('.');
    let (Some(h), Some(p), Some(sig), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let ok = |seg: &str| {
        seg.len() >= 8
            && seg
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '='))
    };
    ok(h) && ok(p) && ok(sig)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Keep the full synthetic credential in the test input without storing one in the source tree.
    const TEST_TOKEN: &str = concat!("ghp_", "1234567890abcdef1234");

    fn sample_secret_har() -> String {
        r#"{
        "log": {
            "version": "1.2",
            "entries": [{
                "startedDateTime": "2026-12-20T10:00:00.000Z",
                "time": 42.0,
                "request": {
                    "method": "POST",
                    "url": "https://api.example.dev/v1/login?token=supersecret99&page=2&custom=$TEST_TOKEN",
                    "headers": [
                        {"name": "Authorization", "value": "Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9.signaturepart123"},
                        {"name": "Cookie", "value": "sid=abc123; theme=dark"}
                    ],
                    "queryString": [
                        {"name": "token", "value": "supersecret99"},
                        {"name": "page", "value": "2"},
                        {"name": "custom", "value": "$TEST_TOKEN"}
                    ],
                    "cookies": [{"name": "sid", "value": "abc123"}],
                    "postData": {
                        "mimeType": "application/json",
                        "text": "{\"user\":\"alice\",\"password\":\"hunter2\",\"nested\":{\"api_key\":\"sk-1234567890abcdef1234\"}}"
                    }
                },
                "response": {
                    "status": 200,
                    "headers": [
                        {"name": "Set-Cookie", "value": "sid=topsecretvalue; Path=/; HttpOnly; SameSite=Lax"}
                    ],
                    "cookies": [{"name": "sid", "value": "topsecretvalue"}],
                    "content": {
                        "size": 50,
                        "mimeType": "application/json",
                        "text": "{\"access_token\":\"jwt_secret_val\",\"ok\":true}"
                    }
                }
            }]
        }
    }"#
        .replace("$TEST_TOKEN", TEST_TOKEN)
    }

    #[test]
    fn is_empty_reports_whether_scrubbed_capture_has_requests() -> Result<()> {
        assert!(!scrub_json("login", &sample_secret_har())?.is_empty());
        let empty = scrub_json("idle", r#"{"log": {"version": "1.2", "entries": []}}"#)?;
        assert!(empty.is_empty());
        Ok(())
    }

    #[test]
    fn scrubs_headers_cookies_query_and_json_body_while_keeping_cookie_attrs() -> Result<()> {
        let scrubbed = scrub_json("login", &sample_secret_har())?;
        let json = scrubbed.to_json_pretty()?;
        for secret in [
            "supersecret99",
            TEST_TOKEN,
            "eyJhbGciOiJIUzI1NiJ9",
            "abc123",
            "hunter2",
            "sk-1234567890abcdef1234",
            "topsecretvalue",
            "jwt_secret_val",
        ] {
            assert!(!json.contains(secret), "leaked secret `{secret}` in:\n{json}");
        }
        assert!(
            json.contains("sid=<redacted>; Path=/; HttpOnly; SameSite=Lax"),
            "{json}"
        );
        assert!(json.contains("page=2"), "{json}");
        assert_eq!(scrubbed.secret_url_params_for(0), ["custom", "token"]);
        assert_eq!(contains_secret_leak(&json), None);
        Ok(())
    }

    const URL_HEADERS_HAR: &str = r#"{
        "log": {
            "version": "1.2",
            "entries": [{
                "startedDateTime": "2026-12-20T10:00:00.000Z",
                "time": 12.0,
                "request": {
                    "method": "GET",
                    "url": "https://app.example.dev/dashboard",
                    "headers": [
                        {"name": "Referer", "value": "https://app.example.dev/callback?token=plainsecret42&tab=home"},
                        {"name": "Origin", "value": "https://alice:pw99@app.example.dev"},
                        {"name": "X-Original-URL", "value": "/sso?api_key=relkey77"}
                    ]
                },
                "response": {
                    "status": 302,
                    "headers": [
                        {"name": "Location", "value": "https://app.example.dev/done?secret=locsec88#access_token=fragtok55&state=ok"},
                        {"name": "Content-Location", "value": "/redir?session_id=relsid66"},
                        {"name": "Link", "value": "<https://api.example.dev/next?token=linktok11>; rel=\"next\""},
                        {"name": "Refresh", "value": "0; url=https://app.example.dev/go?password=refpw22"}
                    ],
                    "content": { "size": 10, "mimeType": "text/plain" }
                }
            }]
        }
    }"#;

    #[test]
    fn scrubs_secrets_in_url_carrying_headers() -> Result<()> {
        let scrubbed = scrub_json("redir", URL_HEADERS_HAR)?;
        let json = scrubbed.to_json_pretty()?;
        for secret in [
            "plainsecret42",
            "alice:pw99",
            "relkey77",
            "locsec88",
            "fragtok55",
            "relsid66",
            "linktok11",
            "refpw22",
        ] {
            assert!(!json.contains(secret), "leaked `{secret}` in:\n{json}");
        }
        assert!(
            json.contains("https://app.example.dev/callback?token=<redacted>&tab=home"),
            "{json}"
        );
        assert!(json.contains("https://<redacted>@app.example.dev"), "{json}");
        assert!(json.contains("#access_token=<redacted>&state=ok"), "{json}");
        assert_eq!(contains_secret_leak(&json), None);
        Ok(())
    }

    #[test]
    fn contains_secret_leak_catches_unredacted_url_carrying_headers() {
        assert_eq!(
            contains_secret_leak(r#"{"name": "Referer", "value": "https://app.example/cb?token=plainsecret42"}"#),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak(r#"{"name": "Location", "value": "/cb?token=plainsecret42"}"#),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak(r#"{"name": "Origin", "value": "https://user:pass@app.example"}"#),
            Some("url-userinfo")
        );
        assert_eq!(
            contains_secret_leak(r#"{"name": "Referer", "value": "https://app.example/cb?token=<redacted>"}"#),
            None
        );
    }

    #[test]
    fn scrub_file_deletes_raw_file_even_on_invalid_json() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drv-har-rawdel-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        let bad = dir.join("broken.har");
        std::fs::write(&bad, format!("{{not valid json {TEST_TOKEN}"))?;
        assert!(scrub_file(&bad, true).is_err());
        assert!(!bad.exists(), "raw invalid HAR must be deleted");
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn scrub_dir_deletes_and_scrubs_subsequent_files_after_bad_file() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drv-har-dir-err-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        let bad = dir.join("a_broken.har");
        let good = dir.join("b_valid.har");
        std::fs::write(&bad, "{not valid json")?;
        std::fs::write(&good, sample_secret_har())?;

        assert!(scrub_dir(&dir, false).is_err());
        assert!(!bad.exists(), "bad HAR must be deleted");
        assert!(!good.exists(), "subsequent raw HAR must also be deleted");

        // Also verify keep_scrubbed=true leaves b_valid.har scrubbed with no raw secrets.
        std::fs::write(&bad, "{still invalid")?;
        std::fs::write(&good, sample_secret_har())?;
        let (scrubbed, errs) = scrub_dir_with_errors(&dir, true)?;
        assert_eq!(errs.len(), 1);
        assert_eq!(scrubbed.len(), 1);
        assert!(!bad.exists());
        let on_disk = std::fs::read_to_string(&good)?;
        assert!(!on_disk.contains("supersecret99") && on_disk.contains("<redacted>"));
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn scrub_dir_rejects_missing_and_non_directory_paths() -> Result<()> {
        let missing = std::env::temp_dir().join(format!("drv-har-missing-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&missing));
        assert!(scrub_dir(&missing, true).is_err(), "missing dir must fail");

        let dir = std::env::temp_dir().join(format!("drv-har-notdir-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        let file = dir.join("single.har");
        std::fs::write(&file, sample_secret_har())?;
        let err = scrub_dir(&file, true);
        assert!(err.is_err(), "file path must fail");
        assert!(file.exists(), "invalid dir check must not delete the file");
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn scrubs_page_titles_and_percent_encoded_secret_params() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drv-har-title-pct-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        let raw = r#"{
            "log": {
                "pages": [
                    {"id": "p1", "title": "https://app.example/?token=page-canary"},
                    {"id": "p2", "title": "Login - https://app.example/?%74oken=title-encoded-canary"}
                ],
                "entries": [{
                    "request": {
                        "method": "GET",
                        "url": "https://app.example/?%74oken=query-canary&%2574oken=double-canary&access%5Ftoken=under-canary&next=https%3A%2F%2Fapp.example%2F%3Ftoken%3Dnested-canary&ok=1",
                        "queryString": [
                            {"name": "%74oken", "value": "qs-canary"}
                        ]
                    },
                    "response": {
                        "status": 200,
                        "content": {"size": 10}
                    }
                }]
            }
        }"#;
        let path = dir.join("home.har");
        std::fs::write(&path, raw)?;
        let hars = scrub_dir(&dir, true)?;
        let on_disk = std::fs::read_to_string(&path)?;
        for canary in [
            "page-canary",
            "title-encoded-canary",
            "query-canary",
            "double-canary",
            "under-canary",
            "nested-canary",
            "qs-canary",
        ] {
            assert!(!on_disk.contains(canary), "leaked `{canary}` in:\n{on_disk}");
        }
        assert!(on_disk.contains("ok=1"), "{on_disk}");
        assert_eq!(contains_secret_leak(&on_disk), None);
        assert_eq!(
            contains_secret_leak("https://app.example/?%74oken=query-canary"),
            Some("secret-url-param")
        );
        let first = hars.first().ok_or_else(|| anyhow::anyhow!("missing scrubbed HAR"))?;
        assert!(
            first.secret_url_params_for(0).iter().any(|p| p == "token"),
            "{:?}",
            first.secret_url_params_for(0)
        );
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn scrubs_secret_tokens_in_url_paths_and_public_leak_catches_them() -> Result<()> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [{
                    "request": {
                        "method": "GET",
                        "url": "https://api.example.dev/v1/$TEST_TOKEN/export;token=matrixsec99",
                        "headers": [
                            {"name": "Referer", "value": "https://api.example.dev/reset/ghp%5Fencodedtoken123456"},
                            {"name": "X-Path", "value": "/v1/sk-1234567890abcdef1234/items"}
                        ]
                    },
                    "response": {
                        "status": 200,
                        "content": {
                            "size": 64,
                            "mimeType": "application/json",
                            "text": "{\"next\":\"https://api.example.dev/v1/gho_9876543210fedcba9876/next\"}"
                        }
                    }
                }]
            }
        }"#
        .replace("$TEST_TOKEN", TEST_TOKEN);
        let scrubbed = scrub_json("path-tok", &raw)?;
        let json = scrubbed.to_json_pretty()?;
        for secret in [
            TEST_TOKEN,
            "matrixsec99",
            "ghp%5Fencodedtoken123456",
            "sk-1234567890abcdef1234",
            "gho_9876543210fedcba9876",
        ] {
            assert!(!json.contains(secret), "leaked `{secret}` in:\n{json}");
        }
        assert!(json.contains("/v1/<redacted>/export;token=<redacted>"), "{json}");
        assert_eq!(scrubbed.secret_url_params_for(0), ["path", "token"]);
        assert_eq!(contains_secret_leak(&json), None);

        // PUBLIC_LEAK guard must catch URL path tokens in full URLs, relative paths, and bare host/path titles.
        for url in [
            format!("https://api.example.dev/v1/{TEST_TOKEN}/export"),
            format!("network: unbounded-response in api.example.dev/v1/{TEST_TOKEN}/export"),
            format!("/v1/{TEST_TOKEN}/export"),
        ] {
            assert_eq!(contains_secret_leak(&url), Some("github-token"));
        }
        assert_eq!(
            contains_secret_leak("https://api.example.dev/v1/ghp%5F1234567890abcdef1234/export"),
            Some("github-token")
        );
        assert_eq!(
            contains_secret_leak("https://api.example.dev/v1/items;token=matrixsec99"),
            Some("secret-url-param")
        );
        Ok(())
    }

    // {"password":"b64_password_canary","user":"alice"}
    const ENCODED_RESP_B64: &str = "eyJwYXNzd29yZCI6ImI2NF9wYXNzd29yZF9jYW5hcnkiLCJ1c2VyIjoiYWxpY2UifQ==";
    // {"api_key":"b64_req_secret"}
    const ENCODED_REQ_B64: &str = "eyJhcGlfa2V5IjoiYjY0X3JlcV9zZWNyZXQifQ==";
    // Invalid UTF-8 bytes (0x1f 0x8b 0x08 0x00)
    const ENCODED_BIN_B64: &str = "H4sIAA==";
    const ENCODED_BODIES_HAR: &str = r#"{
        "log": {
            "version": "1.2",
            "entries": [
                {
                    "request": {
                        "method": "POST",
                        "url": "https://app.example/login",
                        "postData": {
                            "mimeType": "application/json",
                            "encoding": "base64",
                            "text": "eyJhcGlfa2V5IjoiYjY0X3JlcV9zZWNyZXQifQ=="
                        }
                    },
                    "response": {
                        "status": 200,
                        "content": {
                            "size": 52,
                            "mimeType": "application/json",
                            "encoding": "base64",
                            "text": "eyJwYXNzd29yZCI6ImI2NF9wYXNzd29yZF9jYW5hcnkiLCJ1c2VyIjoiYWxpY2UifQ=="
                        }
                    }
                },
                {
                    "request": {"method": "GET", "url": "https://app.example/bin"},
                    "response": {
                        "status": 200,
                        "content": {
                            "size": 4,
                            "mimeType": "application/octet-stream",
                            "encoding": "base64",
                            "text": "H4sIAA=="
                        }
                    }
                },
                {
                    "request": {"method": "GET", "url": "https://app.example/unknown"},
                    "response": {
                        "status": 200,
                        "content": {
                            "size": 12,
                            "mimeType": "application/json",
                            "encoding": "gzip",
                            "text": "opaque-payload-canary"
                        }
                    }
                }
            ]
        }
    }"#;

    #[test]
    fn scrubs_base64_and_unknown_encoded_bodies_before_retention() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drv-har-b64-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("home.har");
        std::fs::write(&path, ENCODED_BODIES_HAR)?;
        let hars = scrub_dir(&dir, true)?;
        assert_eq!(hars.len(), 1);
        let on_disk = std::fs::read_to_string(&path)?;
        for forbidden in [
            ENCODED_RESP_B64,
            ENCODED_REQ_B64,
            ENCODED_BIN_B64,
            "b64_password_canary",
            "b64_req_secret",
            "opaque-payload-canary",
            "\"encoding\"",
        ] {
            assert!(!on_disk.contains(forbidden), "leaked `{forbidden}` in:\n{on_disk}");
        }
        assert!(on_disk.contains("alice"), "non-secret field should remain:\n{on_disk}");
        assert!(on_disk.contains("<redacted>"), "{on_disk}");
        assert_eq!(contains_secret_leak(&on_disk), None);
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    const MULTIPART_FORM_HAR: &str = r#"{
        "log": {
            "version": "1.2",
            "entries": [
                {
                    "request": {
                        "method": "POST",
                        "url": "https://app.example/?token=canary",
                        "postData": {
                            "mimeType": "multipart/form-data; boundary=xyz",
                            "text": "--xyz\r\nContent-Disposition: form-data; name=\"username\"\r\n\r\nalice\r\n--xyz\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\nCanaryPass42\r\n--xyz\r\nContent-Disposition: form-data; name=\"meta\"\r\nContent-Type: application/json\r\n\r\n{\"api_key\":\"CanaryApiKey99\",\"ok\":true}\r\n--xyz\r\nContent-Disposition: form-data; name=\"enc\"\r\nContent-Transfer-Encoding: base64\r\n\r\neyJwYXNzd29yZCI6ImI2NF9wYXNzd29yZF9jYW5hcnkiLCJ1c2VyIjoiYWxpY2UifQ==\r\n--xyz--\r\n"
                        }
                    },
                    "response": {"status": 200}
                },
                {
                    "request": {
                        "method": "POST",
                        "url": "https://app.example/broken-mp",
                        "postData": {
                            "mimeType": "multipart/form-data; boundary=\"missing-delim\"",
                            "text": "unparseable multipart secret CanaryBroken77"
                        }
                    },
                    "response": {"status": 200}
                }
            ]
        }
    }"#;

    #[test]
    fn scrubs_multipart_form_passwords_and_catches_unredacted_in_public_leak() -> Result<()> {
        let scrubbed = scrub_json("multipart", MULTIPART_FORM_HAR)?;
        let json = scrubbed.to_json_pretty()?;
        for secret in [
            "CanaryPass42",
            "CanaryApiKey99",
            "b64_password_canary",
            "CanaryBroken77",
            "canary",
        ] {
            assert!(!json.contains(secret), "leaked `{secret}` in:\n{json}");
        }
        assert!(json.contains("alice"), "non-secret field should remain:\n{json}");
        assert_eq!(contains_secret_leak(&json), None);

        let raw_mp = "--xyz\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\nCanaryPass42\r\n--xyz--\r\n";
        assert_eq!(contains_secret_leak(raw_mp), Some("multipart-secret-field"));
        assert_eq!(contains_secret_leak(MULTIPART_FORM_HAR), Some("multipart-secret-field"));
        Ok(())
    }

    #[test]
    fn malformed_har_errors_never_leak_raw_field_values_and_reject_missing_entries() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drv-har-err-leak-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;

        let cases = [
            r#"{"log":{"entries":[{"request":{"cookies":"session=CanarySensitive42","method":"POST","url":"https://app.example/"},"response":{"status":200}}]}}"#,
            r#"{"log":{"entries":[{"request":{"method":"POST","url":"https://app.example/"},"response":{"status":"CanarySensitive42"}}]}}"#,
            r#"{"log":{}}"#,
        ];
        for (idx, body) in cases.iter().enumerate() {
            let path = dir.join(format!("case-{idx}.har"));
            std::fs::write(&path, body)?;
            let err = scrub_file(&path, true)
                .err()
                .ok_or_else(|| anyhow::anyhow!("case {idx} must fail to parse"))?;
            let rendered = format!("{err:#}");
            assert!(!path.exists(), "raw malformed HAR must be deleted");
            assert!(
                !rendered.contains("CanarySensitive42") && !rendered.contains("session="),
                "parse error leaked raw secret: {rendered}"
            );
            assert!(rendered.contains("parsing HAR for `case-"), "{rendered}");
        }
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn url_userinfo_and_bare_fragment_token_record_secret_url_params() -> Result<()> {
        let raw = r#"{
            "log": {
                "entries": [
                    {
                        "request": {"method": "GET", "url": "https://user:password@app.example/"},
                        "response": {"status": 200}
                    },
                    {
                        "request": {"method": "GET", "url": "https://app.example/#$TEST_TOKEN"},
                        "response": {"status": 200}
                    }
                ]
            }
        }"#
        .replace("$TEST_TOKEN", TEST_TOKEN);
        let scrubbed = scrub_json("creds", &raw)?;
        let json = scrubbed.to_json_pretty()?;
        assert!(!json.contains("user:password"), "{json}");
        assert!(!json.contains(TEST_TOKEN), "{json}");
        assert!(json.contains("https://<redacted>@app.example/"), "{json}");
        assert_eq!(scrubbed.secret_url_params_for(0), ["userinfo"]);
        assert_eq!(scrubbed.secret_url_params_for(1), ["fragment"]);
        assert_eq!(contains_secret_leak(&json), None);
        Ok(())
    }

    #[test]
    fn signed_url_credentials_are_redacted_and_blocked_by_public_leak() -> Result<()> {
        let sig = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let raw = format!(
            r#"{{"log":{{"entries":[
                {{"request":{{"method":"GET","url":"https://other.example/export?X-Amz-Signature={sig}&X-Amz-Credential=demo-cred&X-Amz-Expires=60","headers":[{{"name":"X-Amz-Signature","value":"hdrsig99"}},{{"name":"X-Amz-Credential","value":"hdrcred99"}}]}},"response":{{"status":200,"content":{{"size":3500000}}}}}},
                {{"request":{{"method":"GET","url":"https://storage.example/obj?X-Goog-Signature=gsig123&X-Goog-Credential=gcred456&AWSAccessKeyId=awskey789&GoogleAccessId=gacc012&Key-Pair-Id=kpid345&x-amz-sig=xsig678"}},"response":{{"status":200}}}}
            ]}}}}"#
        );
        let scrubbed = scrub_json("signed", &raw)?;
        let json = scrubbed.to_json_pretty()?;
        for leaked in [
            sig,
            "demo-cred",
            "hdrsig99",
            "hdrcred99",
            "gsig123",
            "gcred456",
            "awskey789",
            "gacc012",
            "kpid345",
            "xsig678",
        ] {
            assert!(!json.contains(leaked), "leaked `{leaked}`:\n{json}");
        }
        assert!(json.contains("X-Amz-Expires=60"), "non-secret TTL preserved:\n{json}");
        assert_eq!(
            scrubbed.secret_url_params_for(0),
            ["X-Amz-Credential", "X-Amz-Signature"]
        );
        assert_eq!(contains_secret_leak(&json), None);
        assert_eq!(
            contains_secret_leak(&format!("https://other.example/export?X-Amz-Signature={sig}")),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak("https://other.example/export?X-Amz-Credential=demo-cred"),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak("https://storage.example/obj?X-Goog-Signature=gsig123"),
            Some("secret-url-param")
        );
        Ok(())
    }

    #[test]
    fn scrubs_multiline_and_comma_joined_set_cookie_headers_and_catches_unredacted_second_cookie() -> Result<()> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [{
                    "request": {
                        "method": "GET",
                        "url": "https://app.example/login",
                        "headers": [
                            {"name": "Cookie", "value": "sid=reqSec1\ncsrft=reqSec2"}
                        ]
                    },
                    "response": {
                        "status": 200,
                        "headers": [
                            {"name": "Set-Cookie", "value": "sid=firstCookieSecret; Path=/; HttpOnly\ncsrf=secondCookieSecret; Path=/; extra=extraAttrSecret"},
                            {"name": "Set-Cookie", "value": "a=thirdCookieSecret; Expires=Wed, 21 Oct 2026 07:28:00 GMT; Path=/; Secure; HttpOnly; SameSite=Lax, b=fourthCookieSecret; Path=/"}
                        ],
                        "content": {"size": 20}
                    }
                }]
            }
        }"#;
        let scrubbed = scrub_json("cookies", raw)?;
        let json = scrubbed.to_json_pretty()?;
        for secret in [
            "reqSec1",
            "reqSec2",
            "firstCookieSecret",
            "secondCookieSecret",
            "extraAttrSecret",
            "thirdCookieSecret",
            "fourthCookieSecret",
        ] {
            assert!(!json.contains(secret), "leaked `{secret}` in:\n{json}");
        }
        assert!(
            json.contains("sid=<redacted>; Path=/; HttpOnly\\ncsrf=<redacted>; Path=/; extra=<redacted>"),
            "{json}"
        );
        assert!(
            json.contains(
                "a=<redacted>; Expires=Wed, 21 Oct 2026 07:28:00 GMT; Path=/; Secure; HttpOnly; SameSite=Lax\\nb=<redacted>; Path=/"
            ),
            "{json}"
        );
        assert_eq!(contains_secret_leak(&json), None);

        // Unredacted second cookie in Set-Cookie JSON must be caught by PUBLIC_LEAK guard.
        let leaked_json =
            r#"{"name": "Set-Cookie", "value": "sid=<redacted>; Path=/; HttpOnly\ncsrf=secondCookieSecret; Path=/"}"#;
        assert_eq!(contains_secret_leak(leaked_json), Some("cookie-header"));
        let leaked_raw = "Set-Cookie: sid=<redacted>; Path=/, csrf=secondCookieSecret; Path=/";
        assert_eq!(contains_secret_leak(leaked_raw), Some("cookie-header"));
        Ok(())
    }

    #[test]
    fn scrubs_oauth_authorization_codes_and_blocks_them_in_public_leak() -> Result<()> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [{
                    "request": {
                        "method": "GET",
                        "url": "https://app.example/oauth/callback?code=demoAuthCode&code_verifier=demoPkceVerifier&state=ok&status_code=200",
                        "headers": [
                            {"name": "Referer", "value": "https://idp.example/authorize?%63ode=encAuthCode"}
                        ],
                        "queryString": [
                            {"name": "code", "value": "demoAuthCode"},
                            {"name": "code_verifier", "value": "demoPkceVerifier"},
                            {"name": "state", "value": "ok"},
                            {"name": "status_code", "value": "200"}
                        ]
                    },
                    "response": {
                        "status": 302,
                        "headers": [
                            {"name": "Location", "value": "https://app.example/done#code=fragAuthCode&state=ok"}
                        ],
                        "content": {"size": 10}
                    }
                }]
            }
        }"#;
        let scrubbed = scrub_json("oauth", raw)?;
        let json = scrubbed.to_json_pretty()?;
        for secret in ["demoAuthCode", "demoPkceVerifier", "encAuthCode", "fragAuthCode"] {
            assert!(!json.contains(secret), "leaked `{secret}` in:\n{json}");
        }
        assert!(json.contains("state=ok"), "non-secret state preserved:\n{json}");
        assert!(
            json.contains("status_code=200"),
            "non-secret status_code preserved:\n{json}"
        );
        assert_eq!(scrubbed.secret_url_params_for(0), ["code", "code_verifier"]);
        assert_eq!(contains_secret_leak(&json), None);

        assert_eq!(
            contains_secret_leak("https://app.example/oauth/callback?code=demoAuthCode&state=ok"),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak("/oauth/callback?code=demoAuthCode"),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak(r#"{"queryString": [{"name": "code", "value": "demoAuthCode"}]}"#),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak("https://app.example/oauth/callback?code=<redacted>&state=ok&status_code=200"),
            None
        );
        Ok(())
    }

    #[test]
    fn scrubs_truncated_json_and_json_encoded_string_passwords_fail_closed() -> Result<()> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [
                    {
                        "request": {
                            "method": "POST",
                            "url": "https://app.example/login",
                            "postData": { "mimeType": "application/json", "text": "{\"password\":\"canary1" }
                        },
                        "response": { "status": 400, "content": { "mimeType": "application/json", "text": "{\"secret\":\"canary2" } }
                    },
                    {
                        "request": {
                            "method": "POST",
                            "url": "https://app.example/nested",
                            "postData": {
                                "mimeType": "application/json",
                                "text": "\"{\\\"password\\\":\\\"canary3\\\"}\""
                            }
                        },
                        "response": {
                            "status": 200,
                            "content": {
                                "mimeType": "application/json",
                                "text": "{\"payload\":\"{\\\"password\\\":\\\"canary4\\\"}\",\"cut\":\"{\\\"password\\\":\\\"canary5\"}"
                            }
                        }
                    },
                    {
                        "request": {
                            "method": "POST",
                            "url": "https://app.example/plain-cut",
                            "postData": { "mimeType": "", "text": "\"{\\\"password\\\":\\\"canary6" }
                        },
                        "response": { "status": 200, "content": { "size": 0 } }
                    }
                ]
            }
        }"#;
        let scrubbed = scrub_json("json-bodies", raw)?;
        let json = scrubbed.to_json_pretty()?;
        for canary in ["canary1", "canary2", "canary3", "canary4", "canary5", "canary6"] {
            assert!(!json.contains(canary), "leaked `{canary}` in:\n{json}");
        }
        assert_eq!(contains_secret_leak(&json), None);
        assert_eq!(
            contains_secret_leak(r#"{"postData":{"text":"{\"password\":\"canary1"}}"#),
            Some("json-secret-field")
        );
        assert_eq!(
            contains_secret_leak(r#"{"postData":{"text":"\"{\\\"password\\\":\\\"canary3\\\"}\""}}"#),
            Some("json-secret-field")
        );
        Ok(())
    }

    #[test]
    fn scrubs_percent_encoded_json_query_and_spa_hash_fragment_secrets() -> Result<()> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [{
                    "request": {
                        "method": "GET",
                        "url": "https://app.example/api/export?filter=%7B%22password%22%3A%22canary4%22%7D&cut=%7B%22password%22%3A%22canary6&safe=%7B%22page%22%3A1%7D&cursor=YWJjZA==#/callback?code=canary5&state=ok",
                        "queryString": [
                            {"name": "filter", "value": "%7B%22password%22%3A%22canary4%22%7D"},
                            {"name": "safe", "value": "%7B%22page%22%3A1%7D"},
                            {"name": "cursor", "value": "YWJjZA=="}
                        ],
                        "headers": [
                            {"name": "Referer", "value": "https://app.example/app#/callback?filter=%7B%22password%22%3A%22canary7%22%7D"}
                        ]
                    },
                    "response": {
                        "status": 302,
                        "headers": [
                            {"name": "Location", "value": "https://app.example/done#%7B%22password%22%3A%22canary8%22%7D"}
                        ],
                        "content": { "size": 10 }
                    }
                }]
            }
        }"#;
        let scrubbed = scrub_json("encoded-query", raw)?;
        let json = scrubbed.to_json_pretty()?;
        for canary in ["canary4", "canary5", "canary6", "canary7", "canary8"] {
            assert!(!json.contains(canary), "leaked `{canary}` in:\n{json}");
        }
        assert!(
            json.contains("safe=%7B%22page%22%3A1%7D"),
            "harmless JSON param kept:\n{json}"
        );
        assert!(json.contains("cursor=YWJjZA=="), "base64 padding kept:\n{json}");
        assert_eq!(scrubbed.secret_url_params_for(0), ["code", "cut", "filter"]);
        assert_eq!(contains_secret_leak(&json), None);
        assert_eq!(
            contains_secret_leak("https://app.example/api/export?filter=%7B%22password%22%3A%22canary4%22%7D"),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak("https://app.example/api/export#/callback?code=canary5"),
            Some("secret-url-param")
        );
        Ok(())
    }

    const UNSUPPORTED_BODIES_AND_SESSION_HEADERS_HAR: &str = r#"{
        "log": {
            "version": "1.2",
            "entries": [
                {
                    "startedDateTime": "2026-12-20T10:00:00.000Z",
                    "time": 42.0,
                    "request": {
                        "method": "POST",
                        "url": "https://app.example/login",
                        "headers": [
                            {"name": "X-Session-Id", "value": "sessionCanary"},
                            {"name": "Session-Id", "value": "sessionCanary2"},
                            {"name": "Mcp-Session-Id", "value": "sessionCanary3"},
                            {"name": "X-SID", "value": "sidCanary"},
                            {"name": "X-CSRF", "value": "csrfHdrCanary"},
                            {"name": "X-Auth", "value": "authHdrCanary"},
                            {"name": "X-Amz-Sig", "value": "sigHdrCanary"},
                            {"name": "Content-Type", "value": "application/xml"},
                            {"name": "X-Request-Id", "value": "req-keep-123"},
                            {"name": "Sec-WebSocket-Key", "value": "dGhlIHNhbXBsZSBub25jZQ=="}
                        ],
                        "postData": {
                            "mimeType": "application/xml",
                            "text": "<login><password>xmlCanary</password></login>"
                        }
                    },
                    "response": {
                        "status": 200,
                        "headers": [
                            {"name": "Access-Control-Allow-Credentials", "value": "true"},
                            {"name": "X-Session-Token", "value": "respSessionCanary"}
                        ],
                        "content": {
                            "size": 90,
                            "mimeType": "text/html",
                            "text": "<input type=\"hidden\" name=\"csrf_token\" value=\"htmlCanary\">"
                        }
                    }
                },
                {
                    "startedDateTime": "2026-12-20T10:00:01.000Z",
                    "time": 20.0,
                    "request": {
                        "method": "POST",
                        "url": "https://app.example/soap",
                        "postData": {
                            "mimeType": "text/yaml",
                            "text": "password: yamlCanary\nuser: alice\n"
                        }
                    },
                    "response": {
                        "status": 200,
                        "content": {
                            "size": 60,
                            "mimeType": "application/graphql",
                            "text": "mutation { login(password: \"gqlCanary\") { token } }"
                        }
                    }
                },
                {
                    "startedDateTime": "2026-12-20T10:00:02.000Z",
                    "time": 15.0,
                    "request": {
                        "method": "POST",
                        "url": "https://app.example/untyped",
                        "postData": {
                            "mimeType": "",
                            "text": "<login><password>untypedXmlCanary</password></login>"
                        }
                    },
                    "response": {
                        "status": 200,
                        "content": {
                            "size": 50,
                            "mimeType": "application/json",
                            "text": "{\"markup\":\"<login><password>jsonXmlCanary</password></login>\",\"ok\":true}"
                        }
                    }
                }
            ]
        }
    }"#;

    #[test]
    fn redacts_unsupported_structured_bodies_and_session_headers() -> Result<()> {
        let scrubbed = scrub_json("xml-session", UNSUPPORTED_BODIES_AND_SESSION_HEADERS_HAR)?;
        let json = scrubbed.to_json_pretty()?;
        for canary in [
            "sessionCanary",
            "sessionCanary2",
            "sessionCanary3",
            "sidCanary",
            "csrfHdrCanary",
            "authHdrCanary",
            "sigHdrCanary",
            "respSessionCanary",
            "xmlCanary",
            "htmlCanary",
            "yamlCanary",
            "gqlCanary",
            "untypedXmlCanary",
            "jsonXmlCanary",
        ] {
            assert!(!json.contains(canary), "leaked `{canary}` in:\n{json}");
        }
        assert!(json.contains("req-keep-123"), "benign X-Request-Id lost:\n{json}");
        assert!(json.contains("dGhlIHNhbXBsZSBub25jZQ=="), "Sec-WebSocket-Key lost");
        assert!(json.contains("Access-Control-Allow-Credentials"), "CORS header lost");
        assert!(json.contains(r#"\"ok\":true"#), "benign JSON field lost:\n{json}");
        assert_eq!(contains_secret_leak(&json), None);

        assert_eq!(
            contains_secret_leak(r#"{"headers":[{"name":"X-Session-Id","value":"sessionCanary"}]}"#),
            Some("secret-header")
        );
        assert_eq!(
            contains_secret_leak("X-Session-Id: sessionCanary"),
            Some("secret-header")
        );
        assert_eq!(
            contains_secret_leak("<login><password>xmlCanary</password></login>"),
            Some("xml-secret-field")
        );
        assert_eq!(
            contains_secret_leak(r#"<input type="hidden" name="csrf_token" value="htmlCanary">"#),
            Some("html-secret-field")
        );
        assert_eq!(
            contains_secret_leak(r#"{"text":"<login><password>xmlCanary</password></login>"}"#),
            Some("xml-secret-field")
        );
        Ok(())
    }

    #[test]
    fn bare_query_tokens_redact_names_in_url_query_string_and_use_safe_label() -> Result<()> {
        let raw = r#"{
            "log": {
                "version": "1.2",
                "entries": [{
                    "request": {
                        "method": "POST",
                        "url": "https://app.example/home?ghp_SYNTHETIC_ONLY&ghp_SYNTHETIC_KV=val1&%67hp_SYNTHETIC_ENC&<login><password>xmlQueryCanary</password></login>&page=2",
                        "queryString": [
                            {"name": "ghp_SYNTHETIC_ONLY", "value": ""},
                            {"name": "ghp_SYNTHETIC_KV", "value": "val1"},
                            {"name": "%67hp_SYNTHETIC_ENC", "value": ""},
                            {"name": "page", "value": "2"}
                        ],
                        "postData": {
                            "mimeType": "application/x-www-form-urlencoded",
                            "params": [{"name": "ghp_SYNTHETIC_POST", "value": ""}]
                        }
                    },
                    "response": {"status": 200, "content": {"size": 0}}
                }]
            }
        }"#;
        let scrubbed = scrub_json("home", raw)?;
        let json = scrubbed.to_json_pretty()?;
        for secret in [
            "ghp_SYNTHETIC_ONLY",
            "ghp_SYNTHETIC_KV",
            "ghp_SYNTHETIC_ENC",
            "%67hp_SYNTHETIC_ENC",
            "xmlQueryCanary",
            "ghp_SYNTHETIC_POST",
        ] {
            assert!(!json.contains(secret), "leaked `{secret}` in:\n{json}");
        }
        assert!(json.contains("page=2"), "benign param lost:\n{json}");
        assert_eq!(scrubbed.secret_url_params_for(0), ["query"]);
        assert_eq!(contains_secret_leak(&json), None);
        assert!(is_secret_or_redacted_pair(REDACTED, ""));
        assert!(is_secret_or_redacted_pair("ghp_SYNTHETIC_ONLY", ""));
        assert_eq!(
            contains_secret_leak("https://app.example/home?ghp_SYNTHETIC_ONLY"),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak(r#"{"queryString":[{"name":"ghp_SYNTHETIC_ONLY","value":""}]}"#),
            Some("secret-url-param")
        );
        Ok(())
    }

    const UNDERSCORE_AND_PASSWORD_VARIANTS_HAR: &str = r#"{
        "log": {
            "version": "1.2",
            "entries": [{
                "request": {
                    "method": "POST",
                    "url": "https://app.example/reset?password1=exampleOnly123&password2=exampleOnly456&password_confirmation=exampleOnly789&page=1",
                    "headers": [
                        {"name": "X_API_KEY", "value": "sampleApiKey123"},
                        {"name": "X_PRIVATE_KEY", "value": "samplePrivKey123"},
                        {"name": "X-Request-Id", "value": "req-keep-42"}
                    ],
                    "queryString": [
                        {"name": "password1", "value": "exampleOnly123"},
                        {"name": "password2", "value": "exampleOnly456"},
                        {"name": "password_confirmation", "value": "exampleOnly789"},
                        {"name": "page", "value": "1"}
                    ],
                    "cookies": [
                        {"name": "sid", "value": "reqCookieVal", "path": "/oauth/token=reqPathSecret123"}
                    ],
                    "postData": {
                        "mimeType": "application/json",
                        "text": "{\"password1\":\"bodyPass1\",\"password2\":\"bodyPass2\",\"password_confirmation\":\"bodyPassConfirm\",\"pwd1\":\"bodyPwd1\",\"pass_confirm\":\"bodyPassConf\",\"ok\":true}"
                    }
                },
                "response": {
                    "status": 200,
                    "headers": [
                        {"name": "API_KEY", "value": "respApiKey123"}
                    ],
                    "cookies": [
                        {
                            "name": "session",
                            "value": "respCookieVal",
                            "path": "/oauth/token=samplePath123",
                            "domain": "app.example",
                            "sameSite": "Lax"
                        },
                        {
                            "name": "prefs",
                            "value": "dark",
                            "path": "/app"
                        }
                    ],
                    "content": {"size": 10}
                }
            }]
        }
    }"#;

    #[test]
    fn scrubs_underscore_headers_password_variants_and_structured_cookie_paths() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("drover-har-r18-scrub-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("reset.har");
        std::fs::write(&path, UNDERSCORE_AND_PASSWORD_VARIANTS_HAR)?;

        let scrubbed = scrub_file(&path, true)?;
        let saved = std::fs::read_to_string(&path)?;
        drop(std::fs::remove_dir_all(&dir));

        for secret in [
            "exampleOnly123",
            "exampleOnly456",
            "exampleOnly789",
            "sampleApiKey123",
            "samplePrivKey123",
            "respApiKey123",
            "reqCookieVal",
            "reqPathSecret123",
            "respCookieVal",
            "samplePath123",
            "bodyPass1",
            "bodyPass2",
            "bodyPassConfirm",
            "bodyPwd1",
            "bodyPassConf",
        ] {
            assert!(!saved.contains(secret), "saved HAR leaked `{secret}`:\n{saved}");
        }
        assert!(saved.contains("page=1"), "benign query param lost:\n{saved}");
        assert!(saved.contains("req-keep-42"), "benign header lost:\n{saved}");
        assert!(saved.contains(r#""path": "/oauth/token=<redacted>""#), "{saved}");
        assert!(saved.contains(r#""path": "/app""#), "benign cookie path lost:\n{saved}");
        assert_eq!(
            scrubbed.secret_url_params_for(0),
            ["password1", "password2", "password_confirmation"]
        );
        assert_eq!(contains_secret_leak(&saved), None);
        Ok(())
    }

    #[test]
    fn detects_underscore_headers_password_variants_and_cookie_path_leaks() {
        assert_eq!(
            contains_secret_leak(r#"{"headers":[{"name":"X_API_KEY","value":"sampleApiKey123"}]}"#),
            Some("secret-header")
        );
        assert_eq!(
            contains_secret_leak("X_API_KEY: sampleApiKey123"),
            Some("secret-header")
        );
        assert_eq!(
            contains_secret_leak("https://app.example/reset?password_confirmation=exampleOnly123"),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak("https://app.example/reset?password1=exampleOnly123&password2=exampleOnly456"),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak(
                r#"{"cookies":[{"name":"session","value":"<redacted>","path":"/oauth/token=samplePath123"}]}"#
            ),
            Some("secret-url-param")
        );
    }

    const NESTED_PARAMS_AND_JSON_PAIRS_HAR: &str = r#"{
        "log": {
            "version": "1.2",
            "entries": [{
                "request": {
                    "method": "GET",
                    "url": "https://app.example/data?account%5Bsid%5D=syntheticSession123&users%5B0%5D%5Bsession%5D=syntheticSess456&auth.code=syntheticCode789&filter%5Bstatus_code%5D=200&page=1",
                    "queryString": [
                        {"name": "account[sid]", "value": "syntheticSession123"},
                        {"name": "users[0][session]", "value": "syntheticSess456"},
                        {"name": "auth.code", "value": "syntheticCode789"},
                        {"name": "filter[status_code]", "value": "200"},
                        {"name": "page", "value": "1"}
                    ]
                },
                "response": {
                    "status": 200,
                    "content": {
                        "size": 128,
                        "mimeType": "application/json",
                        "text": "[{\"name\":\"password\",\"value\":\"syntheticPassword123\"},{\"name\":\"password\",\"type\":\"hidden\",\"value\":\"syntheticHiddenPass456\"},{\"key\":\"account[sid]\",\"value\":\"syntheticPairSid789\"},{\"name\":\"username\",\"value\":\"alice\"}]"
                    }
                }
            }]
        }
    }"#;

    #[test]
    fn scrubs_nested_param_names_and_json_name_value_pairs() -> Result<()> {
        let scrubbed = scrub_json("nested", NESTED_PARAMS_AND_JSON_PAIRS_HAR)?;
        let json = scrubbed.to_json_pretty()?;
        for secret in [
            "syntheticSession123",
            "syntheticSess456",
            "syntheticCode789",
            "syntheticPassword123",
            "syntheticHiddenPass456",
            "syntheticPairSid789",
        ] {
            assert!(!json.contains(secret), "leaked `{secret}` in:\n{json}");
        }
        assert!(json.contains("filter%5Bstatus_code%5D=200"), "{json}");
        assert!(json.contains("page=1"), "{json}");
        assert!(json.contains("alice"), "benign JSON pair value lost:\n{json}");
        assert_eq!(
            scrubbed.secret_url_params_for(0),
            ["account[sid]", "auth.code", "users[0][session]"]
        );
        assert_eq!(contains_secret_leak(&json), None);
        Ok(())
    }

    #[test]
    fn detects_nested_param_names_and_json_name_value_pair_leaks() {
        assert_eq!(
            contains_secret_leak("https://app.example/data?account%5Bsid%5D=syntheticSession123"),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak("https://app.example/data?account[sid]=syntheticSession123"),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak("account[sid]=syntheticSession123"),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak(r#"{"queryString":[{"name":"account[sid]","value":"syntheticSession123"}]}"#),
            Some("secret-url-param")
        );
        assert_eq!(
            contains_secret_leak(r#"[{"name":"password","value":"syntheticPassword123"}]"#),
            Some("secret-header")
        );
        assert_eq!(
            contains_secret_leak(r#"[{"name":"password","type":"hidden","value":"syntheticPassword123"}]"#),
            Some("json-secret-field")
        );
        assert_eq!(
            contains_secret_leak(
                "```json\n{\"items\":[{\"name\":\"password\",\"type\":\"hidden\",\"value\":\"syntheticPassword123\"}]}\n```"
            ),
            Some("json-secret-field")
        );
        assert_eq!(
            contains_secret_leak(r#"[{"name":"password","value":"<redacted>"},{"name":"username","value":"alice"}]"#),
            None
        );
    }

    const JSON_KEYS_AND_TUPLES_HAR: &str = r#"{
        "log": {
            "version": "1.2",
            "entries": [{
                "request": {
                    "method": "POST",
                    "url": "https://app.example/batch",
                    "postData": {
                        "mimeType": "application/json",
                        "text": "{\"urls\":{\"https://app.example/cb?token=keyUrlTok111&page=1\":{\"status\":200},\"https://keyUser:keyPass@app.example/items\":{\"ok\":true},\"/reset/$TEST_TOKEN?api_key=keyRelApi222\":{\"ok\":true},\"https://app.example/frag#access_token=keyFrag333\":1,\"https://app.example/clean?page=2\":{\"keep\":\"benign-url-val\"}},\"headers\":[[\"Authorization\",\"rawTupleAuth444\"],[\"X-Api-Key\",\"rawTupleApiKey555\"],[\"Proxy-Authorization\",\"Basic dXNlcjpwYXNz\"],[\"Cookie\",\"sid=rawTupleCookie666\"],[\"Set-Cookie\",\"sid=rawTupleSetCookie777; Path=/\"],[\"password\",\"rawTuplePass888\"],[\"account[sid]\",\"rawTupleNestedSid999\"],[\"token\",null],[\"Location\",\"https://app.example/next?token=tupleLocTok000&page=3\"],[\"X-Request-Id\",\"req-tuple-keep-42\"],[\"Access-Control-Allow-Origin\",\"*\"]]}"
                    }
                },
                "response": {
                    "status": 200,
                    "content": {
                        "size": 64,
                        "mimeType": "application/json",
                        "text": "{\"GET https://respUser:respPass@app.example/me?token=respKeyTok123\":\"ok\",\"pairs\":[[\"Authorization\",\"Bearer respTupleBearer456\"],[\"$TEST_TOKEN\",\"respTupleSecretLabel789\"]]}"
                    }
                }
            }]
        }
    }"#;

    #[test]
    fn scrubs_json_object_key_urls_and_two_element_credential_tuples_in_retained_har() -> Result<()> {
        let raw = JSON_KEYS_AND_TUPLES_HAR.replace("$TEST_TOKEN", TEST_TOKEN);
        let dir = std::env::temp_dir().join(format!("drover-har-json-key-tuple-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("batch.har");
        std::fs::write(&path, &raw)?;

        let _scrubbed = scrub_file(&path, true)?;
        let saved = std::fs::read_to_string(&path)?;
        drop(std::fs::remove_dir_all(&dir));

        for secret in [
            "keyUrlTok111",
            "keyUser:keyPass",
            TEST_TOKEN,
            "keyRelApi222",
            "keyFrag333",
            "rawTupleAuth444",
            "rawTupleApiKey555",
            "dXNlcjpwYXNz",
            "rawTupleCookie666",
            "rawTupleSetCookie777",
            "rawTuplePass888",
            "rawTupleNestedSid999",
            "tupleLocTok000",
            "respUser:respPass",
            "respKeyTok123",
            "respTupleBearer456",
            "respTupleSecretLabel789",
        ] {
            assert!(!saved.contains(secret), "retained HAR leaked `{secret}`:\n{saved}");
        }
        assert!(
            saved.contains("https://app.example/cb?token=<redacted>&page=1"),
            "{saved}"
        );
        assert!(saved.contains("https://<redacted>@app.example/items"), "{saved}");
        assert!(saved.contains("benign-url-val"), "benign key value lost:\n{saved}");
        assert!(saved.contains("req-tuple-keep-42"), "benign tuple lost:\n{saved}");
        assert!(saved.contains("Access-Control-Allow-Origin"), "{saved}");
        assert!(
            saved.contains("page=3"),
            "benign query param in tuple URL lost:\n{saved}"
        );
        assert_eq!(contains_secret_leak(&saved), None);
        Ok(())
    }

    #[test]
    fn detects_json_object_key_url_and_two_element_tuple_leaks() {
        assert_eq!(
            contains_secret_leak(r#"{"headers":[["Authorization","rawTupleAuth444"]]}"#),
            Some("secret-header")
        );
        assert_eq!(
            contains_secret_leak(r#"{"pairs":[["password","rawTuplePass888"]]}"#),
            Some("secret-header")
        );
        assert_eq!(
            contains_secret_leak(r#"{"pairs":[["code","rawTupleCode888"]]}"#),
            Some("json-secret-field")
        );
        assert_eq!(
            contains_secret_leak(r#"{"headers":[["Cookie","sid=rawTupleCookie666"]]}"#),
            Some("cookie-header")
        );
        assert_eq!(
            contains_secret_leak("```json\n{\"headers\":[[\"Authorization\",\"rawTupleAuth444\"]]}\n```"),
            Some("secret-header")
        );
        assert_eq!(
            contains_secret_leak(
                r#"{"response":{"content":{"text":"{\"https://keyUser:keyPass@app.example/items\":\"ok\"}"}}}"#
            ),
            Some("url-userinfo")
        );
        assert_eq!(
            contains_secret_leak(
                r#"{"headers":[["Authorization","<redacted>"],["Cookie","<redacted>"],["X-Request-Id","req-42"]]}"#
            ),
            None
        );
    }
}
