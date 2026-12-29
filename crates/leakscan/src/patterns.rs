use crate::LeakFinding;

const GH_CLASSIC: &str = concat!("gh", "p_");
const GH_OAUTH: &str = concat!("gh", "o_");
const GH_USER: &str = concat!("gh", "u_");
const GH_SERVER: &str = concat!("gh", "s_");
const GH_REFRESH: &str = concat!("gh", "r_");
const GH_PAT: &str = concat!("github_", "pat_");
const ANTHROPIC: &str = concat!("sk-", "ant-");
const OPENAI_PROJ: &str = concat!("sk-", "proj-");
const GOOGLE_API: &str = concat!("AI", "za");
const AWS_AKIA: &str = concat!("AK", "IA");
const AWS_ASIA: &str = concat!("AS", "IA");
const PEM_BEGIN: &str = "-----BEGIN ";
const PEM_PRIV_TAIL: &str = concat!("PRIV", "ATE KEY-----");

fn is_alnum(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

fn is_word_boundary_before(bytes: &[u8], idx: usize) -> bool {
    idx == 0
        || bytes
            .get(idx - 1)
            .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
}

fn is_word_boundary_after(bytes: &[u8], idx: usize) -> bool {
    bytes.get(idx).is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
}

fn has_prefixed_token(line: &str, prefix: &str, min_tail: usize, allow_dash_under: bool) -> bool {
    let bytes = line.as_bytes();
    let mut start = 0;
    while let Some(rel) = line.get(start..).and_then(|s| s.find(prefix)) {
        let pos = start + rel;
        let tail_start = pos + prefix.len();
        if is_word_boundary_before(bytes, pos) {
            let tail = bytes.get(tail_start..).unwrap_or_default();
            let count = tail
                .iter()
                .take_while(|&&b| {
                    if allow_dash_under {
                        is_token_char(b)
                    } else {
                        is_alnum(b)
                    }
                })
                .count();
            if count >= min_tail {
                return true;
            }
        }
        start = tail_start;
    }
    false
}

fn has_aws_key(line: &str, prefix: &str) -> bool {
    let bytes = line.as_bytes();
    let mut start = 0;
    while let Some(rel) = line.get(start..).and_then(|s| s.find(prefix)) {
        let pos = start + rel;
        let tail_start = pos + prefix.len();
        let end = tail_start + 16;
        if is_word_boundary_before(bytes, pos)
            && is_word_boundary_after(bytes, end)
            && bytes
                .get(tail_start..end)
                .is_some_and(|s| s.len() == 16 && s.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
        {
            return true;
        }
        start = tail_start;
    }
    false
}

fn has_slack_token(line: &str) -> bool {
    let bytes = line.as_bytes();
    let marker = concat!("xo", "x");
    let mut start = 0;
    while let Some(rel) = line.get(start..).and_then(|s| s.find(marker)) {
        let pos = start + rel;
        let tail_start = pos + marker.len();
        if is_word_boundary_before(bytes, pos)
            && bytes
                .get(tail_start)
                .is_some_and(|b| matches!(b, b'b' | b'a' | b'p' | b'r' | b's'))
            && bytes.get(tail_start + 1) == Some(&b'-')
        {
            let rest = bytes.get(tail_start + 2..).unwrap_or_default();
            let count = rest.iter().take_while(|&&b| is_alnum(b) || b == b'-').count();
            if count >= 20 {
                return true;
            }
        }
        start = tail_start;
    }
    false
}

fn has_pem_private_key(line: &str) -> bool {
    let Some(pos) = line.find(PEM_BEGIN) else {
        return false;
    };
    let rest = line.get(pos + PEM_BEGIN.len()..).unwrap_or_default();
    let Some(end) = rest.find(PEM_PRIV_TAIL) else {
        return false;
    };
    let label = rest.get(..end).unwrap_or_default();
    label.len() <= 32 && label.bytes().all(|b| b.is_ascii_uppercase() || b == b' ')
}

fn has_url_credentials(line: &str) -> bool {
    for scheme in ["https://", "http://"] {
        let mut start = 0;
        while let Some(rel) = line.get(start..).and_then(|s| s.find(scheme)) {
            let auth_start = start + rel + scheme.len();
            let rest = line.get(auth_start..).unwrap_or_default();
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | ')' | '>'))
                .unwrap_or(rest.len());
            let authority = rest.get(..end).unwrap_or_default();
            if let Some((userinfo, host)) = authority.rsplit_once('@') {
                if !host.is_empty() {
                    if let Some((_, pass)) = userinfo.split_once(':') {
                        let lower = pass.to_ascii_lowercase();
                        let placeholder = pass.is_empty()
                            || pass.starts_with('$')
                            || pass.starts_with('<')
                            || pass.starts_with('{')
                            || matches!(
                                lower.as_str(),
                                "pass" | "password" | "token" | "secret" | "redacted" | "xxx"
                            );
                        if !placeholder && pass.len() >= 8 {
                            return true;
                        }
                    }
                }
            }
            start = auth_start;
        }
    }
    false
}

pub(crate) fn matches_private_name(line_lower: &str, name: &str) -> bool {
    let needle = name.trim().to_ascii_lowercase();
    if needle.len() < 3 {
        return false;
    }
    line_lower.contains(&needle)
}

fn detect_secret_kinds(line: &str) -> Vec<&'static str> {
    let mut kinds = Vec::new();
    if has_prefixed_token(line, GH_CLASSIC, 20, false) {
        kinds.push("github-classic-token");
    }
    if has_prefixed_token(line, GH_OAUTH, 20, false)
        || has_prefixed_token(line, GH_USER, 20, false)
        || has_prefixed_token(line, GH_SERVER, 20, false)
        || has_prefixed_token(line, GH_REFRESH, 20, false)
    {
        kinds.push("github-token");
    }
    if has_prefixed_token(line, GH_PAT, 20, true) {
        kinds.push("github-pat");
    }
    if has_prefixed_token(line, ANTHROPIC, 20, true) {
        kinds.push("anthropic-key");
    }
    if has_prefixed_token(line, OPENAI_PROJ, 20, true) {
        kinds.push("openai-project-key");
    }
    if has_prefixed_token(line, GOOGLE_API, 30, true) {
        kinds.push("google-api-key");
    }
    if has_slack_token(line) {
        kinds.push("slack-token");
    }
    if has_aws_key(line, AWS_AKIA) || has_aws_key(line, AWS_ASIA) {
        kinds.push("aws-access-key");
    }
    if has_pem_private_key(line) {
        kinds.push("private-key");
    }
    if has_url_credentials(line) {
        kinds.push("url-credentials");
    }
    kinds
}

#[must_use]
pub(crate) fn scan_text(location: &str, text: &str, private_names: &[String]) -> Vec<LeakFinding> {
    let mut out = Vec::new();
    let has_private = private_names.iter().any(|n| n.trim().len() >= 3);
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        for kind in detect_secret_kinds(line) {
            out.push(LeakFinding {
                kind: kind.to_string(),
                location: location.to_string(),
                line: Some(line_no),
            });
        }
        if has_private {
            let lower = line.to_ascii_lowercase();
            if private_names.iter().any(|n| matches_private_name(&lower, n)) {
                out.push(LeakFinding {
                    kind: "private-name".to_string(),
                    location: location.to_string(),
                    line: Some(line_no),
                });
            }
        }
    }
    out
}

#[must_use]
pub(crate) fn is_sensitive_filename(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        ".env" | ".env.local" | ".env.production" | ".env.staging" | "id_rsa" | "id_ed25519" | "id_ecdsa"
    ) {
        return true;
    }
    if lower.starts_with(".env.")
        && !matches!(
            lower.as_str(),
            ".env.example" | ".env.sample" | ".env.template" | ".env.test"
        )
    {
        return true;
    }
    std::path::Path::new(&lower)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext, "p12" | "pfx" | "key"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_filenames_distinguish_examples_from_real_secrets() {
        assert!(is_sensitive_filename(".env"));
        assert!(is_sensitive_filename("deploy/.env.production"));
        assert!(is_sensitive_filename("certs/signing.p12"));
        assert!(is_sensitive_filename("ssh/id_ed25519"));
        assert!(!is_sensitive_filename(".env.example"));
        assert!(!is_sensitive_filename("crates/core/src/lib.rs"));
    }

    #[test]
    fn url_credentials_ignore_placeholders_and_catch_real_secrets() {
        let safe = "https://user:<redacted>@example.com/repo.git and https://user:$TOKEN@example.com";
        assert_eq!(scan_text("doc", safe, &[]), Vec::<LeakFinding>::new());
        let bad = "https://bot:supersecret9988@dev.azure.com/org/proj/_git/repo";
        let hits = scan_text("doc", bad, &[]);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits.first().map(|h| h.kind.as_str()), Some("url-credentials"));
    }
}
