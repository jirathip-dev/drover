#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedUrl {
    pub scheme: String,
    pub authority: String,
    pub path: String,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

impl ParsedUrl {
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
        if extract_host(authority).is_empty() {
            return None;
        }
        Some(Self {
            scheme: scheme_raw.to_ascii_lowercase(),
            authority: authority.to_string(),
            path: path.to_string(),
            query,
            fragment,
        })
    }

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
}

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

pub(crate) fn format_query_pairs(pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| if v.is_empty() { k.clone() } else { format!("{k}={v}") })
        .collect::<Vec<_>>()
        .join("&")
}

pub(crate) fn percent_decode_query(raw: &str) -> String {
    percent_decode_iter(raw, true)
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_urls() {
        let u = ParsedUrl::parse("https://Api.Example.Dev:8443/v1/users/42?page=1#top");
        assert_eq!(
            u,
            Some(ParsedUrl {
                scheme: "https".into(),
                authority: "Api.Example.Dev:8443".into(),
                path: "/v1/users/42".into(),
                query: Some("page=1".into()),
                fragment: Some("top".into()),
            })
        );
        assert_eq!(ParsedUrl::parse("https://me@:8443/v1"), None);
    }
}
