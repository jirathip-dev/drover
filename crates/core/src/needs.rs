//! Declared feature setup needs collected at build time from `crates/core/needs/*.toml`.
//!
//! Every repo convention path (`.drover/`, `.gatekeeper/`, `.agents/`) lives in one TOML file
//! and is referenced by [`path`] instead of raw string literals.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "all registry schema variants are supported by build.rs and setup_scan"
)]
pub(crate) enum When {
    Always,
    Role(&'static str),
    Job(&'static str),
    Key(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "all registry schema variants are supported by build.rs and setup_scan"
)]
pub(crate) enum Kind {
    File(&'static str),
    Key(&'static str),
    Secret(&'static str),
    Tool(&'static str),
    Recipe(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NeedSpec {
    #[allow(dead_code, reason = "links every generated Need variant into ALL")]
    pub(crate) need: Need,
    pub(crate) id: &'static str,
    pub(crate) feature: &'static str,
    pub(crate) when: When,
    pub(crate) kind: Kind,
    pub(crate) fix: &'static str,
    pub(crate) required: bool,
    pub(crate) check: bool,
}

include!(concat!(env!("OUT_DIR"), "/needs_gen.rs"));

pub(crate) fn all() -> &'static [NeedSpec] {
    ALL
}

pub(crate) fn gatekeeper_check_cmd() -> String {
    format!("./{} check", path(Need::GatekeeperRun))
}

pub(crate) fn gatekeeper_baseline_prefix() -> String {
    format!("{}/", path(Need::GatekeeperBaseline))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn registry_contains_expected_paths() {
        assert_ne!(all().len(), 0);
        assert_eq!(path(Need::VerifyRecipe), ".drover/verify.md");
        assert_eq!(path(Need::ArchToml), ".drover/arch.toml");
        assert_eq!(path(Need::ToolsToml), ".agents/tools.toml");
        assert_eq!(path(Need::GatekeeperRun), ".gatekeeper/run");
        assert_eq!(gatekeeper_check_cmd(), "./.gatekeeper/run check");
    }

    #[test]
    fn no_undeclared_repo_path_literals_in_core_src() {
        let src_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);
        files.sort();

        let forbidden = [".drover/", ".gatekeeper/", ".agents/", "secret:"];
        let mut violations = Vec::new();

        for file in files {
            let rel = file.strip_prefix(&src_dir).unwrap_or(&file);
            if rel == Path::new("needs.rs") || rel.starts_with("tests") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let prod = strip_cfg_test(&text);
            for (line, lit) in extract_string_literals(&prod) {
                if let Some(bad) = forbidden.iter().find(|pat| lit.contains(*pat)) {
                    violations.push(format!("{}:{line}: literal contains `{bad}` -> {lit:?}", rel.display()));
                }
            }
        }

        assert!(
            violations.is_empty(),
            "undeclared repo path literals found outside needs.rs (use needs::path instead):\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn strip_cfg_test_keeps_production_code_after_test_items() {
        let sample = "\
const BEFORE: &str = \"ok\";
#[cfg(test)]
use crate::fake;
#[cfg(test)]
fn test_helper() {
    let _ = \".drover/ignored-in-fn\";
    let brace = '}';
}
const AFTER_FN: &str = \".drover/caught-after-fn\";
#[cfg(test)]
mod tests {
    const INSIDE: &str = \".gatekeeper/ignored-in-mod\";
}
const AFTER_MOD: &str = \".agents/caught-after-mod\";
";
        let prod = strip_cfg_test(sample);
        let lits: Vec<(usize, String)> = extract_string_literals(&prod);
        assert_eq!(
            lits,
            vec![
                (1, "ok".into()),
                (9, ".drover/caught-after-fn".into()),
                (14, ".agents/caught-after-mod".into()),
            ]
        );
    }

    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }

    /// Blank out only items annotated with `#[cfg(test)]`, preserving newlines so line numbers stay accurate.
    fn strip_cfg_test(src: &str) -> String {
        let bytes = src.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0usize;

        while i < bytes.len() {
            if let Some(after_attr) = match_cfg_test_attr(src, i) {
                let end = skip_annotated_item(src, bytes, after_attr);
                for &b in bytes.get(i..end).unwrap_or(&[]) {
                    out.push(if b == b'\n' { b'\n' } else { b' ' });
                }
                i = end;
                continue;
            }
            if let Some(next_i) = skip_non_code_token(src, bytes, i) {
                out.extend_from_slice(bytes.get(i..next_i).unwrap_or(&[]));
                i = next_i;
                continue;
            }
            if let Some(&b) = bytes.get(i) {
                out.push(b);
            }
            i += 1;
        }
        String::from_utf8(out).unwrap_or_default()
    }

    fn match_cfg_test_attr(src: &str, start: usize) -> Option<usize> {
        let rest = src.get(start..)?;
        if rest.starts_with("#[cfg(test)]") {
            return Some(start + "#[cfg(test)]".len());
        }
        None
    }

    fn skip_annotated_item(src: &str, bytes: &[u8], mut i: usize) -> usize {
        let mut brace_depth = 0usize;
        let mut paren_depth = 0usize;
        let mut bracket_depth = 0usize;
        let mut saw_brace = false;

        while i < bytes.len() {
            if let Some(next_i) = skip_non_code_token(src, bytes, i) {
                i = next_i;
                continue;
            }
            let b = bytes.get(i).copied().unwrap_or(0);
            match b {
                b'(' => paren_depth += 1,
                b')' => paren_depth = paren_depth.saturating_sub(1),
                b'[' => bracket_depth += 1,
                b']' => bracket_depth = bracket_depth.saturating_sub(1),
                b'{' => {
                    brace_depth += 1;
                    saw_brace = true;
                }
                b'}' => {
                    brace_depth = brace_depth.saturating_sub(1);
                    if saw_brace && brace_depth == 0 {
                        return i + 1;
                    }
                }
                b';' if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 => {
                    return i + 1;
                }
                _ => {}
            }
            i += 1;
        }
        bytes.len()
    }

    fn skip_non_code_token(src: &str, bytes: &[u8], i: usize) -> Option<usize> {
        let b = bytes.get(i).copied()?;
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            let mut j = i + 2;
            while j < bytes.len() && bytes.get(j) != Some(&b'\n') {
                j += 1;
            }
            return Some(j);
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let mut dummy_line = 0usize;
            return Some(skip_block_comment(bytes, i + 2, &mut dummy_line));
        }
        if b == b'r' {
            let mut dummy_line = 0usize;
            if let Some((next_i, _)) = read_raw_string(src, bytes, i, &mut dummy_line) {
                return Some(next_i);
            }
        }
        if b == b'"' {
            let mut dummy_line = 0usize;
            let (next_i, _) = read_quoted_string(src, bytes, i + 1, &mut dummy_line);
            return Some(next_i);
        }
        if b == b'\'' {
            return skip_char_literal(bytes, i);
        }
        None
    }

    fn skip_char_literal(bytes: &[u8], i: usize) -> Option<usize> {
        let next = bytes.get(i + 1).copied()?;
        if next == b'\\' {
            let mut j = i + 2;
            while j < bytes.len() && bytes.get(j) != Some(&b'\n') {
                if bytes.get(j) == Some(&b'\'') {
                    return Some(j + 1);
                }
                j += 1;
            }
            return None;
        }
        if next != b'\'' && next != b'\n' && bytes.get(i + 2) == Some(&b'\'') {
            return Some(i + 3);
        }
        None
    }

    fn extract_string_literals(src: &str) -> Vec<(usize, String)> {
        let bytes = src.as_bytes();
        let mut out = Vec::new();
        let mut i = 0usize;
        let mut line = 1usize;

        while i < bytes.len() {
            let b = bytes.get(i).copied().unwrap_or(0);
            if b == b'\n' {
                line += 1;
                i += 1;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                while i < bytes.len() && bytes.get(i) != Some(&b'\n') {
                    i += 1;
                }
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i = skip_block_comment(bytes, i + 2, &mut line);
                continue;
            }
            if b == b'r' {
                if let Some((next_i, lit)) = read_raw_string(src, bytes, i, &mut line) {
                    out.push((line, lit));
                    i = next_i;
                    continue;
                }
            }
            if b == b'"' {
                let start_line = line;
                let (next_i, lit) = read_quoted_string(src, bytes, i + 1, &mut line);
                out.push((start_line, lit));
                i = next_i;
                continue;
            }
            if b == b'\'' {
                if let Some(next_i) = skip_char_literal(bytes, i) {
                    i = next_i;
                    continue;
                }
            }
            i += 1;
        }
        out
    }

    fn skip_block_comment(bytes: &[u8], mut i: usize, line: &mut usize) -> usize {
        let mut depth = 1usize;
        while i < bytes.len() && depth > 0 {
            match (bytes.get(i), bytes.get(i + 1)) {
                (Some(b'\n'), _) => {
                    *line += 1;
                    i += 1;
                }
                (Some(b'/'), Some(b'*')) => {
                    depth += 1;
                    i += 2;
                }
                (Some(b'*'), Some(b'/')) => {
                    depth -= 1;
                    i += 2;
                }
                _ => i += 1,
            }
        }
        i
    }

    fn read_quoted_string(src: &str, bytes: &[u8], mut i: usize, line: &mut usize) -> (usize, String) {
        let start = i;
        while i < bytes.len() {
            let b = bytes.get(i).copied().unwrap_or(0);
            if b == b'\n' {
                *line += 1;
                i += 1;
            } else if b == b'\\' {
                i = (i + 2).min(bytes.len());
            } else if b == b'"' {
                let lit = src.get(start..i).unwrap_or("").to_string();
                return (i + 1, lit);
            } else {
                i += 1;
            }
        }
        (bytes.len(), src.get(start..).unwrap_or("").to_string())
    }

    fn read_raw_string(src: &str, bytes: &[u8], start_r: usize, line: &mut usize) -> Option<(usize, String)> {
        if start_r > 0 {
            let prev = bytes.get(start_r - 1).copied().unwrap_or(0);
            if prev.is_ascii_alphanumeric() || prev == b'_' {
                return None;
            }
        }
        let mut i = start_r + 1;
        let mut hashes = 0usize;
        while bytes.get(i) == Some(&b'#') {
            hashes += 1;
            i += 1;
        }
        if bytes.get(i) != Some(&b'"') {
            return None;
        }
        i += 1;
        let content_start = i;
        while i < bytes.len() {
            if bytes.get(i) == Some(&b'\n') {
                *line += 1;
                i += 1;
                continue;
            }
            if bytes.get(i) == Some(&b'"') && has_hashes(bytes, i + 1, hashes) {
                let lit = src.get(content_start..i).unwrap_or("").to_string();
                return Some((i + 1 + hashes, lit));
            }
            i += 1;
        }
        Some((bytes.len(), src.get(content_start..).unwrap_or("").to_string()))
    }

    fn has_hashes(bytes: &[u8], start: usize, count: usize) -> bool {
        (0..count).all(|offset| bytes.get(start + offset) == Some(&b'#'))
    }
}
