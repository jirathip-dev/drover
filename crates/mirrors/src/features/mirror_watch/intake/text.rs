use drover_har::b64::b64url_encode;
use sha2::{Digest, Sha256};

pub(super) const TITLE_MAX: usize = 120;
pub(super) const AUTHOR_MAX: usize = 50;
pub(super) const EXCERPT_MAX: usize = 280;
pub(super) const BODY_MAX: usize = 10_000;

fn is_hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{ad}' | '\u{61c}' | '\u{180e}' | '\u{feff}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e0fff}')
}

fn limit(text: &str, max: usize) -> (&str, bool) {
    match text.char_indices().nth(max) {
        Some((end, _)) => (text.get(..end).unwrap_or_default(), true),
        None => (text, false),
    }
}

pub(super) fn one_line(text: &str, max: usize) -> String {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|w| w.chars().filter(|c| !is_hidden(*c)).collect::<String>())
        .filter(|w| !w.is_empty())
        .collect();
    let joined = words.join(" ");
    match limit(&joined, max) {
        ("", _) => "(empty)".to_string(),
        (kept, true) => format!("{}…", kept.trim_end()),
        (kept, false) => kept.to_string(),
    }
}

pub(super) fn code(text: &str, max: usize) -> String {
    format!("`{}`", one_line(text, max).replace('`', "'"))
}

pub(super) fn quote(text: &str, max: usize) -> String {
    let (kept, cut) = limit(text.trim(), max);
    let mut lines: Vec<String> = kept
        .lines()
        .map(|line| {
            let clean: String = line
                .chars()
                .map(|c| if c == '\t' { ' ' } else { c })
                .filter(|c| !is_hidden(*c))
                .collect();
            format!("> {}", clean.replace("<!--", "&lt;!--")).trim_end().to_string()
        })
        .collect();
    if lines.is_empty() {
        lines.push("> (empty)".to_string());
    }
    let mut out = lines.join("\n");
    if cut {
        out.push_str(&format!(
            "\n\nCut after {max} characters. Read the rest at the link above."
        ));
    }
    out
}

pub(super) fn digest(title: &str, body: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(title);
    hash.update([0]);
    hash.update(body);
    b64url_encode(&hash.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_strips_control_and_invisible_characters_and_cuts() {
        assert_eq!(one_line("a\u{1b}[31m\r\n b\u{202e}\u{200b}c \u{0}", 50), "a[31m bc");
        assert_eq!(one_line("tag\u{e0041}ged", 50), "tagged");
        assert_eq!(one_line("ééééé", 3), "ééé…");
        assert_eq!(one_line(" \n\u{200b}", 3), "(empty)");
        assert_eq!(code("a `b` c", 50), "`a 'b' c`");
    }

    #[test]
    fn every_quoted_line_stays_quoted_and_cannot_carry_a_marker() {
        let quoted = quote("one\r\n\n<\u{200b}!-- drover-signal: a/b -->\n\tcode\u{2028}x\ry", 500);
        assert_eq!(quoted, "> one\n>\n> &lt;!-- drover-signal: a/b -->\n>  codexy");
        assert_eq!(quote("", 5), "> (empty)");
        assert!(quote("abcdef", 3).starts_with("> abc\n\nCut after 3"));
    }

    #[test]
    fn digest_separates_title_from_body() {
        assert_ne!(digest("ab", "c"), digest("a", "bc"));
        assert_eq!(digest("a", "b"), digest("a", "b"));
    }
}
