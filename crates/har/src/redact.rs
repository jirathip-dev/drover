use crate::b64::b64url_decode;
use crate::scrub::{contains_secret_leak, is_secret_header_name, scrub_free_text, REDACTED};

const AROUND_WORD: [char; 17] = [
    '"', '\'', '`', '*', '(', ')', '[', ']', '{', '}', ',', ';', '.', ':', '!', '?', '\\',
];
const NOT_IN_VALUE: [&str; 6] = ["<", "{", "(", "$", "::", "://"];
const AFTER_HEADER: &[usize] = &[6, 6];
const AFTER_BEARER: &[usize] = &[6, 12];
const AFTER_BASIC: &[usize] = &[12];
const MORE_WITHOUT_DIGITS: usize = 10;

fn is_credential(word: &str, min: usize) -> bool {
    if NOT_IN_VALUE.iter().any(|part| word.contains(part)) {
        return false;
    }
    let has_letter = word.contains(|c: char| c.is_ascii_alphabetic());
    let has_digit = word.contains(|c: char| c.is_ascii_digit());
    let is_one_word = word.chars().all(|c| c.is_ascii_alphabetic());
    let is_login = || {
        let decoded = b64url_decode(word).ok().and_then(|bytes| String::from_utf8(bytes).ok());
        decoded.is_some_and(|text| text.contains(':') && !text.contains(char::is_control))
    };
    (has_letter && has_digit && word.len() >= min)
        || (is_one_word && word.len() >= min.saturating_add(MORE_WITHOUT_DIGITS))
        || (min < usize::MAX && is_login())
}

fn values_after(word: &str) -> &'static [usize] {
    if word.eq_ignore_ascii_case("bearer") {
        AFTER_BEARER
    } else if word.eq_ignore_ascii_case("basic") {
        AFTER_BASIC
    } else {
        &[]
    }
}

fn is_secret_name(word: &str) -> bool {
    let name = word.trim_matches(AROUND_WORD).to_ascii_lowercase();
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    name.chars().all(is_name) && is_secret_header_name(&name)
}

fn without_credentials(text: &str) -> String {
    let mut expected: &[usize] = &[];
    let mut before = "";
    let mut safe = String::with_capacity(text.len());
    for piece in text.split_inclusive(char::is_whitespace) {
        let is_sign = matches!(piece.trim(), "=" | ":");
        let (name, rest) = match piece.split_once([':', '=']) {
            Some((_, rest)) if is_sign => (before, rest),
            Some((name, rest)) => (name, rest),
            None => ("", piece),
        };
        let has_name = is_secret_name(name);
        let rest = if has_name { rest } else { piece };
        if has_name {
            expected = AFTER_HEADER;
            safe.push_str(piece.strip_suffix(rest).unwrap_or_default());
        }
        let word = rest.trim().trim_matches(AROUND_WORD);
        if piece == "\n" {
            expected = &[];
        } else if !word.is_empty() {
            before = word;
            let (min, later) = expected.split_first().unwrap_or((&usize::MAX, &[]));
            if is_credential(word, *min) {
                expected = &[];
                safe.push_str(&rest.replacen(word, REDACTED, 1));
                continue;
            }
            let next = values_after(word);
            expected = if next.is_empty() { later } else { next };
        }
        safe.push_str(rest);
    }
    safe
}

fn without_marks(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let is_mark = c == '#'
            && !plain.ends_with(char::is_alphanumeric)
            && chars
                .peek()
                .is_none_or(|next| next.is_whitespace() || "#[!".contains(*next));
        if !is_mark {
            plain.push(c);
        }
    }
    plain
}

/// Check prose such as Markdown for secrets, also for a credential in the middle of a sentence. Headings and attributes like `#[test]` are not read as parts of a URL.
#[must_use]
pub fn prose_secret_leak(text: &str) -> Option<&'static str> {
    contains_secret_leak(&without_marks(text)).or_else(|| (without_credentials(text) != text).then_some("credential"))
}

/// Replace what looks like a secret in prose, line by line. The caller must check the result: a secret that spans lines can stay.
#[must_use]
pub fn redact_lines(text: &str) -> String {
    let lines: Vec<String> = without_credentials(text)
        .lines()
        .map(|line| {
            if prose_secret_leak(line).is_none() {
                return line.to_string();
            }
            let said = line.trim_start().trim_start_matches('#').trim_start();
            let start = line.strip_suffix(said).unwrap_or_default();
            format!("{start}{}", scrub_free_text(&without_marks(said)))
        })
        .collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = concat!("ghp_", "1234567890abcdef1234");

    #[test]
    fn only_a_line_with_a_secret_changes_and_it_keeps_its_start() {
        let text = format!("  at  main.rs:4\n\n    sent {TOKEN} to the host\n### Uses {TOKEN}\n  done");
        let redacted = redact_lines(&text);
        assert_eq!(
            redacted,
            "  at  main.rs:4\n\n    sent <redacted> to the host\n### Uses <redacted>\n  done"
        );
        assert_eq!(prose_secret_leak(&redacted), None);
    }

    #[test]
    fn markdown_and_attributes_are_not_secrets_and_do_not_hide_one() {
        let plain = "# Findings\n### Answer\n#### 1\nAdd `#[must_use]` and #[test], see #12.\n#";
        assert_eq!(prose_secret_leak(plain), None);
        for text in [
            format!("### {TOKEN}"),
            format!("###{TOKEN}"),
            format!("#[{TOKEN}]"),
            "### password: hunter2".to_string(),
            "see ##access_token=abc123".to_string(),
            "https://app.example/cb#access_token=abc123".to_string(),
        ] {
            assert!(prose_secret_leak(&text).is_some(), "{text}");
        }
    }

    #[test]
    fn bug_197_a_credential_in_the_middle_of_a_sentence_is_found_and_cut_out() {
        let value = "exampleopaquevalue123";
        for (said, left) in [
            (
                "sent Authorization: Bearer {} to it",
                "sent Authorization: Bearer <redacted> to it",
            ),
            (
                "- **Authorization:** Token {}.",
                "- **Authorization:** Token <redacted>.",
            ),
            ("it sent `Bearer {}`, then", "it sent `Bearer <redacted>`, then"),
            ("used bearer token {}", "used bearer token <redacted>"),
            ("with X-Api-Key={} set", "with X-Api-Key=<redacted> set"),
            ("now set api_key = {}", "now set api_key = <redacted>"),
            (
                "a header\nAuthorization:Bearer\n{}",
                "a header\nAuthorization:Bearer\n<redacted>",
            ),
        ] {
            assert_eq!(without_credentials(&said.replace("{}", value)), left);
            assert!(prose_secret_leak(&said.replace("{}", value)).is_some(), "{said}");
            assert!(!redact_lines(&said.replace("{}", value)).contains(value), "{said}");
        }
        let login = "it says Basic dXNlcjpwYXNz here";
        assert_eq!(redact_lines(login), "it says Basic <redacted> here");
        for prose in [
            "The bearer token is checked before the authorization, and a basic authentication check follows.",
            "Without Authorization: the request is refused. Send Authorization: Bearer <token> with it.",
            "All bearer tokens (RFC 6750) expire. A basic JavaScript client sent 3 of them in the session: 12 calls.",
        ] {
            assert_eq!(prose_secret_leak(prose), None, "{prose}");
        }
    }
}
