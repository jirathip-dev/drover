use super::url::{format_query_pairs, parse_query_pairs, percent_decode_path, percent_decode_query, ParsedUrl};
use serde_json::Value;

pub const REDACTED: &str = drover_laws::public_guard::REDACTED;

fn scrub_query_pairs_str(raw_query: &str) -> String {
    let mut pairs = parse_query_pairs(raw_query);
    for (k, v) in &mut pairs {
        if k == REDACTED || is_secret_query_name(k) {
            *k = REDACTED.to_string();
            if !v.is_empty() {
                *v = REDACTED.to_string();
            }
        } else if is_secret_or_redacted_pair(k, v) {
            *v = REDACTED.to_string();
        }
    }
    format_query_pairs(&pairs)
}

fn scrub_fragment_str(frag: &str, depth: usize) -> String {
    if frag.is_empty() {
        return frag.to_string();
    }
    if frag == REDACTED || depth >= 4 || is_secret_value(frag) {
        return REDACTED.to_string();
    }
    if frag.contains("://") || frag.starts_with('/') || frag.contains('?') || frag.contains('#') {
        return scrub_url_string_depth(frag, depth + 1);
    }
    if frag.contains('=') {
        return scrub_query_pairs_str(frag);
    }
    if is_secret_query_value(frag) {
        return REDACTED.to_string();
    }
    if frag.contains('/') {
        return scrub_path_str(frag);
    }
    frag.to_string()
}

fn scrub_path_subpart(part: &str) -> String {
    if part.is_empty() {
        return part.to_string();
    }
    if part.contains('=') {
        return scrub_query_pairs_str(part);
    }
    if part == REDACTED || detect_path_token_secret(part).is_some() || contains_structured_path_secret(part) {
        return REDACTED.to_string();
    }
    let parts: Vec<&str> = part
        .split(':')
        .map(|sub| {
            if detect_path_token_secret(sub).is_some() {
                REDACTED
            } else {
                sub
            }
        })
        .collect();
    parts.join(":")
}

fn scrub_path_str(path: &str) -> String {
    path.split('/')
        .map(|seg| seg.split(';').map(scrub_path_subpart).collect::<Vec<_>>().join(";"))
        .collect::<Vec<_>>()
        .join("/")
}

fn scrub_url_string(raw: &str) -> String {
    scrub_url_string_depth(raw, 0)
}

fn scrub_url_string_depth(raw: &str, depth: usize) -> String {
    if depth >= 4 {
        return REDACTED.to_string();
    }
    if let Some(mut parsed) = ParsedUrl::parse(raw) {
        if let Some((userinfo, host_port)) = parsed.authority.rsplit_once('@') {
            parsed.authority = if userinfo.is_empty() {
                host_port.to_string()
            } else {
                format!("{REDACTED}@{host_port}")
            };
        }
        parsed.path = scrub_path_str(&parsed.path);
        parsed.query = parsed.query.as_deref().map(scrub_query_pairs_str);
        parsed.fragment = parsed.fragment.map(|f| scrub_fragment_str(&f, depth + 1));
        return parsed.to_url_string();
    }
    let (before_frag, frag) = match raw.split_once('#') {
        Some((a, b)) => (a, Some(b)),
        None => (raw, None),
    };
    let mut out = match before_frag.split_once('?') {
        Some((path, q)) => format!("{}?{}", scrub_path_str(path), scrub_query_pairs_str(q)),
        None => scrub_path_str(before_frag),
    };
    if let Some(f) = frag {
        out.push('#');
        out.push_str(&scrub_fragment_str(f, depth + 1));
    }
    out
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
        let scrubbed = scrub_url_string(clean);
        return tok.replacen(clean, &scrubbed, 1);
    }
    if clean.contains('/') {
        let scrubbed = scrub_path_str(clean);
        if scrubbed != clean {
            return tok.replacen(clean, &scrubbed, 1);
        }
    }
    if clean.contains('=') && has_unredacted_secret_pair(clean) {
        let scrubbed = scrub_query_pairs_str(clean);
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

pub(crate) fn scrub_free_text(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return text.to_string();
    }
    if is_secret_value(trimmed) {
        return REDACTED.to_string();
    }
    if is_url_like(trimmed) {
        return scrub_url_string(trimmed);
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

pub(crate) fn is_secret_header_name(lower: &str) -> bool {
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

pub(crate) fn is_secret_param_name(name: &str) -> bool {
    if matches_secret_param_name(name) {
        return true;
    }
    (name.contains('%') || name.contains('+')) && matches_secret_param_name(&percent_decode_query(name))
}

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

    const TEST_TOKEN: &str = concat!("ghp_", "1234567890abcdef1234");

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
    fn detects_secret_tokens_in_url_paths() {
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
    }

    #[test]
    fn detects_multipart_fields_and_every_set_cookie_value() {
        let multipart = "--xyz\r\nContent-Disposition: form-data; name=\"password\"\r\n\r\nCanaryPass42\r\n--xyz--\r\n";
        assert_eq!(contains_secret_leak(multipart), Some("multipart-secret-field"));
        let in_json =
            serde_json::json!({"postData": {"mimeType": "multipart/form-data; boundary=xyz", "text": multipart}});
        assert_eq!(
            contains_secret_leak(&in_json.to_string()),
            Some("multipart-secret-field")
        );
        for cookies in [
            r#"{"name": "Set-Cookie", "value": "sid=<redacted>; Path=/; HttpOnly\ncsrf=secondCookieSecret; Path=/"}"#,
            "Set-Cookie: sid=<redacted>; Path=/, csrf=secondCookieSecret; Path=/",
        ] {
            assert_eq!(contains_secret_leak(cookies), Some("cookie-header"), "{cookies}");
        }
    }

    #[test]
    fn detects_secret_url_params_also_when_they_are_encoded_or_after_a_hash() {
        let sig = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        for url in [
            &format!("https://other.example/export?X-Amz-Signature={sig}"),
            "https://other.example/export?X-Amz-Credential=demo-cred",
            "https://storage.example/obj?X-Goog-Signature=gsig123",
            "https://app.example/?%74oken=query-canary",
            "https://app.example/oauth/callback?code=demoAuthCode&state=ok",
            "/oauth/callback?code=demoAuthCode",
            r#"{"queryString": [{"name": "code", "value": "demoAuthCode"}]}"#,
            "https://app.example/api/export?filter=%7B%22password%22%3A%22canary4%22%7D",
            "https://app.example/api/export#/callback?code=canary5",
            "https://app.example/home?ghp_SYNTHETIC_ONLY",
            r#"{"queryString":[{"name":"ghp_SYNTHETIC_ONLY","value":""}]}"#,
        ] {
            assert_eq!(contains_secret_leak(url), Some("secret-url-param"), "{url}");
        }
        assert_eq!(
            contains_secret_leak("https://app.example/oauth/callback?code=<redacted>&state=ok&status_code=200"),
            None
        );
        assert!(is_secret_or_redacted_pair(REDACTED, ""));
        assert!(is_secret_or_redacted_pair("ghp_SYNTHETIC_ONLY", ""));
    }

    #[test]
    fn detects_passwords_in_truncated_json_and_json_encoded_strings() {
        for text in [
            r#"{"postData":{"text":"{\"password\":\"canary1"}}"#,
            r#"{"postData":{"text":"\"{\\\"password\\\":\\\"canary3\\\"}\""}}"#,
        ] {
            assert_eq!(contains_secret_leak(text), Some("json-secret-field"), "{text}");
        }
    }

    #[test]
    fn detects_session_headers_and_secrets_in_markup() {
        for (text, kind) in [
            (
                r#"{"headers":[{"name":"X-Session-Id","value":"sessionCanary"}]}"#,
                "secret-header",
            ),
            ("X-Session-Id: sessionCanary", "secret-header"),
            ("<login><password>xmlCanary</password></login>", "xml-secret-field"),
            (
                r#"<input type="hidden" name="csrf_token" value="htmlCanary">"#,
                "html-secret-field",
            ),
            (
                r#"{"text":"<login><password>xmlCanary</password></login>"}"#,
                "xml-secret-field",
            ),
            (
                r#"{"mimeType":"text/html","text":"<input type=\"hidden\" name=\"csrf_token\" value=\"htmlCanary\">"}"#,
                "html-secret-field",
            ),
        ] {
            assert_eq!(contains_secret_leak(text), Some(kind), "{text}");
        }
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

    #[test]
    fn a_nested_password_pair_in_a_string_is_detected() {
        for text in [
            r#"{"content":{"text":"[{\"name\":\"password\",\"value\":\"syntheticPassword123\"}]"}}"#,
            r#"{"content":{"text":"[{\"name\":\"password\",\"type\":\"hidden\",\"value\":\"syntheticPassword123\"}]"}}"#,
        ] {
            assert!(contains_secret_leak(text).is_some(), "{text}");
        }
    }

    #[test]
    fn free_text_is_scrubbed_of_secrets_in_urls_and_a_scrubbed_url_stays_the_same() {
        const SHORT: &str = "ghp_SYNTHETIC_ONLY";
        let app = "https://app.example";
        for (url, want) in [
            (format!("{app}/open?next={SHORT}"), "/open?next=<redacted>"),
            (format!("{app}/open?token=abc&page=1"), "/open?token=<redacted>&page=1"),
            (format!("{app}/open?{SHORT}"), "/open?<redacted>"),
            (format!("{app}/open?{SHORT}=1"), "/open?<redacted>=<redacted>"),
            (format!("{app}/open#{SHORT}"), "/open#<redacted>"),
            (format!("{app}/open#next={SHORT}"), "/open#next=<redacted>"),
            (format!("{app}/open#{SHORT}=1"), "/open#<redacted>"),
            (format!("{app}/open/{SHORT}/rows"), "/open/<redacted>/rows"),
            (format!("{app}/open/rows;{SHORT}"), "/open/rows;<redacted>"),
            (format!("{app}/open/id:{SHORT}"), "/open/id:<redacted>"),
            (format!("{app}/open/next={SHORT}"), "/open/next=<redacted>"),
            (
                format!("{app}/app#/callback?code=abc"),
                "/app#/callback?code=<redacted>",
            ),
            (format!("{app}/open?page=2"), "/open?page=2"),
        ] {
            let once = scrub_free_text(&format!("went to {url} twice"));
            assert_eq!(once, format!("went to {app}{want} twice"));
            let scrubbed = scrub_url_string(&url);
            assert_eq!(contains_secret_leak(&scrubbed), None, "{scrubbed}");
            assert_eq!(scrub_url_string(&scrubbed), scrubbed);
        }
        assert_eq!(
            scrub_free_text("https://me:pass@app.example/open"),
            "https://<redacted>@app.example/open"
        );
        assert_eq!(scrub_free_text("/cb?token=abc&page=1"), "/cb?token=<redacted>&page=1");
    }
}
