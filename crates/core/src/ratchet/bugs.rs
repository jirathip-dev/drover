//! Bug-test coverage and mutation-survivor scanner (`drover ratchet bugs`, ADR S7).
//!
//! Scans a checkout for:
//! - tests linked to a fixed bug (`bug_<n>_*` in Rust/TS tests and proptests, `bug-<n>.toml` sim seeds), and
//! - surviving mutants listed in `.gatekeeper/baseline/rust-mutants.txt` (from `drover#5`'s `cargo-mutants` recipe).

use super::recipe::Lang;
use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Environment variable used by `ShellRunner` to pass a repo's fixed bug/`repro` issue numbers
/// (comma-separated, or empty string when none exist) to child `drover ratchet bugs` processes.
pub(crate) const FIXED_BUGS_ENV: &str = "DROVER_FIXED_BUGS";

/// Parse `DROVER_FIXED_BUGS` from the process environment, returning `Some(set)` whenever set
/// (including `Some(empty)` when set to `""`).
#[must_use]
pub fn fixed_bugs_from_env() -> Option<BTreeSet<u64>> {
    let raw = std::env::var(FIXED_BUGS_ENV).ok()?;
    Some(parse_fixed_bugs_list(&raw))
}

pub(crate) fn parse_fixed_bugs_list(raw: &str) -> BTreeSet<u64> {
    raw.split(',')
        .filter_map(|part| part.trim().parse::<u64>().ok().filter(|&n| n > 0))
        .collect()
}

pub(crate) fn format_fixed_bugs_list(bugs: &BTreeSet<u64>) -> String {
    bugs.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
}

/// Merged issues of `repo` that were queued `--repro`, filed as a counterexample, or labelled `bug`/`repro`
/// in drover's event log (ADR S7).
pub fn fixed_bug_issues(svc: &crate::service::DroverService, repo: &str) -> Result<BTreeSet<u64>> {
    svc.with_store_ro(|s| super::store::fixed_bug_issues(s, repo))?
}

/// How a bug is covered by tests in the repository (ordered weakest to strongest).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BugKind {
    Regression,
    Seed,
    Property,
}

/// One bug-linked test or simulation seed found in the checkout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BugHit {
    pub bug: u64,
    pub kind: BugKind,
    pub file: String,
    pub name: String,
}

/// One distinct covered bug (keeping the strongest kind when multiple tests cover the same bug).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BugSummary {
    pub bug: u64,
    pub kind: BugKind,
    pub file: String,
    pub name: String,
}

/// Output of `drover ratchet bugs --root <dir>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BugReport {
    pub root: String,
    pub count: usize,
    pub covered: Vec<BugSummary>,
    pub hits: Vec<BugHit>,
}

/// Output of `drover ratchet bugs --root <dir> --mutants`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MutantReport {
    pub root: String,
    pub baseline_path: String,
    pub configured: bool,
    pub survivors: usize,
}

/// Directory names skipped when walking a repository tree for tests and proofs.
const IGNORED_DIRS: [&str; 12] = [
    ".git",
    "target",
    "node_modules",
    "dist",
    "build",
    ".next",
    ".build",
    ".venv",
    "venv",
    "vendor",
    ".cargo",
    "coverage",
];

/// Relative path of gatekeeper's `rust/mutants` survivor baseline file.
pub(crate) fn rust_mutants_baseline() -> String {
    format!(
        "{}/rust-mutants.txt",
        crate::needs::path(crate::needs::Need::GatekeeperBaseline)
    )
}

pub(crate) fn is_ts_ext(ext: &str) -> bool {
    matches!(ext, "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
}

/// Walk `root` deterministically in sorted path order, skipping build/VCS directories.
pub(crate) fn walk_files(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    walk_dir(root, root, &mut out)?;
    Ok(out)
}

fn walk_dir(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();
    for path in entries {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if !IGNORED_DIRS.contains(&name) {
                walk_dir(root, &path, out)?;
            }
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
    Ok(())
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn try_skip_raw_string(bytes: &[u8], i: usize) -> Option<usize> {
    if bytes.get(i) != Some(&b'r') {
        return None;
    }
    if let Some(prev) = i.checked_sub(1).and_then(|p| bytes.get(p)) {
        let is_byte_prefix = *prev == b'b'
            && i.checked_sub(2)
                .and_then(|p| bytes.get(p))
                .is_none_or(|b| !is_ident_byte(*b));
        if is_ident_byte(*prev) && !is_byte_prefix {
            return None;
        }
    }
    let mut j = i + 1;
    let mut hashes = 0usize;
    while bytes.get(j) == Some(&b'#') {
        hashes += 1;
        j += 1;
    }
    if bytes.get(j) != Some(&b'"') {
        return None;
    }
    j += 1;
    while j < bytes.len() {
        if bytes.get(j) == Some(&b'"') {
            let end = j + 1;
            let tail = bytes.get(end..end + hashes);
            if tail.is_some_and(|s| s.iter().all(|b| *b == b'#')) {
                return Some(end + hashes);
            }
        }
        j += 1;
    }
    Some(bytes.len())
}

fn skip_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut j = start + 1;
    while let Some(&b) = bytes.get(j) {
        if b == b'\\' {
            j = (j + 2).min(bytes.len());
            continue;
        }
        if b == quote {
            return j + 1;
        }
        j += 1;
    }
    bytes.len()
}

fn skip_block_comment(bytes: &[u8], start: usize, nested: bool) -> usize {
    let mut j = start + 2;
    let mut depth = 1usize;
    while j < bytes.len() && depth > 0 {
        if nested && bytes.get(j..j + 2) == Some(b"/*") {
            depth += 1;
            j += 2;
        } else if bytes.get(j..j + 2) == Some(b"*/") {
            depth -= 1;
            j += 2;
        } else {
            j += 1;
        }
    }
    j
}

fn push_masked(out: &mut Vec<u8>, slice: &[u8]) {
    for &b in slice {
        out.push(if b == b'\n' { b'\n' } else { b' ' });
    }
}

fn try_skip_c_comment(bytes: &[u8], i: usize, nested_block: bool) -> Option<usize> {
    if bytes.get(i..i + 2) == Some(b"//") {
        let end = bytes
            .get(i..)
            .and_then(|s| s.iter().position(|&b| b == b'\n'))
            .map_or(bytes.len(), |p| i + p);
        return Some(end);
    }
    if bytes.get(i..i + 2) == Some(b"/*") {
        return Some(skip_block_comment(bytes, i, nested_block));
    }
    None
}

/// Replace Rust comments, string literals, raw strings, and char literals with spaces while preserving newlines.
pub(crate) fn strip_rust_literals_and_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let skipped = try_skip_c_comment(bytes, i, true)
            .or_else(|| try_skip_raw_string(bytes, i))
            .or_else(|| (bytes.get(i) == Some(&b'"')).then(|| skip_quoted(bytes, i, b'"')))
            .or_else(|| {
                (bytes.get(i) == Some(&b'\'') && is_rust_char_literal(bytes, i)).then(|| skip_quoted(bytes, i, b'\''))
            });
        if let Some(end) = skipped {
            push_masked(&mut out, bytes.get(i..end).unwrap_or_default());
            i = end;
        } else {
            if let Some(&b) = bytes.get(i) {
                out.push(b);
            }
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_rust_char_literal(bytes: &[u8], i: usize) -> bool {
    match bytes.get(i + 1) {
        Some(&b'\\') => true,
        Some(&b) if b != b'\'' && b != b'\n' => bytes.get(i + 2) == Some(&b'\''),
        _ => false,
    }
}

/// Replace JS/TS line and block comments with spaces while optionally masking string/template literals.
pub(crate) fn strip_js_comments(src: &str, mask_strings: bool) -> String {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if let Some(end) = try_skip_c_comment(bytes, i, false) {
            push_masked(&mut out, bytes.get(i..end).unwrap_or_default());
            i = end;
        } else if let Some(&q) = bytes.get(i).filter(|&&b| matches!(b, b'"' | b'\'' | b'`')) {
            let end = skip_quoted(bytes, i, q);
            let slice = bytes.get(i..end).unwrap_or_default();
            if mask_strings {
                push_masked(&mut out, slice);
            } else {
                out.extend_from_slice(slice);
            }
            i = end;
        } else {
            if let Some(&b) = bytes.get(i) {
                out.push(b);
            }
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_seed_bug(rel: &str) -> Option<(u64, String)> {
    let name = Path::new(rel).file_name()?.to_str()?;
    let digits = name.strip_prefix("bug-")?.strip_suffix(".toml")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let bug = digits.parse::<u64>().ok().filter(|&n| n > 0)?;
    Some((bug, name.to_string()))
}

fn parse_bug_ident(rest: &str) -> Option<(u64, String)> {
    let tail = rest.strip_prefix("bug_")?;
    let digit_end = tail.bytes().take_while(u8::is_ascii_digit).count();
    if digit_end == 0 {
        return None;
    }
    let bug = tail.get(..digit_end)?.parse::<u64>().ok().filter(|&n| n > 0)?;
    let after = tail.get(digit_end..)?;
    if !after.starts_with('_') {
        return None;
    }
    let slug_len = after.get(1..)?.bytes().take_while(|&b| is_ident_byte(b)).count();
    if slug_len == 0 {
        return None;
    }
    let full = rest.get(..4 + digit_end + 1 + slug_len)?;
    Some((bug, full.to_string()))
}

/// Update brace-depth tracker for a `proptest! { ... }` block on one cleaned line.
pub(crate) fn step_proptest_block(line: &str, depth: &mut usize, pending: &mut bool) {
    if line.contains("proptest!") {
        *pending = true;
    }
    for ch in line.chars() {
        if ch == '{' {
            if *pending {
                *depth = 1;
                *pending = false;
            } else if *depth > 0 {
                *depth += 1;
            }
        } else if ch == '}' && *depth > 0 {
            *depth -= 1;
        }
    }
}

pub(crate) fn extract_rust_fn_name(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while let Some(pos) = line.get(i..)?.find("fn") {
        let abs = i + pos;
        let before_ok = abs
            .checked_sub(1)
            .and_then(|p| bytes.get(p))
            .is_none_or(|b| !is_ident_byte(*b));
        let after = abs + 2;
        let after_ws = bytes.get(after).is_some_and(u8::is_ascii_whitespace);
        if before_ok && after_ws {
            let rest = line.get(after..)?.trim_start();
            let len = rest.bytes().take_while(|&b| is_ident_byte(b)).count();
            if len > 0 {
                return rest.get(..len);
            }
        }
        i = after;
    }
    None
}

fn scan_rust_file(rel: &str, src: &str, hits: &mut Vec<BugHit>) {
    let cleaned = strip_rust_literals_and_comments(src);
    let mut proptest_depth = 0usize;
    let mut proptest_pending = false;
    let mut prop_attr = false;
    for line in cleaned.lines() {
        let trimmed = line.trim();
        let in_proptest = proptest_depth > 0;
        if trimmed.contains("#[proptest") || trimmed.contains("#[quickcheck") {
            prop_attr = true;
        }
        if let Some(fn_name) = extract_rust_fn_name(trimmed) {
            if let Some((bug, ident)) = parse_bug_ident(fn_name) {
                let kind = if in_proptest || prop_attr {
                    BugKind::Property
                } else {
                    BugKind::Regression
                };
                hits.push(BugHit {
                    bug,
                    kind,
                    file: rel.to_string(),
                    name: ident,
                });
            }
            prop_attr = false;
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            prop_attr = false;
        }
        step_proptest_block(trimmed, &mut proptest_depth, &mut proptest_pending);
    }
}

fn scan_ts_file(rel: &str, src: &str, hits: &mut Vec<BugHit>) {
    let cleaned = strip_js_comments(src, false);
    let has_fc = cleaned.contains("fc.assert") || cleaned.contains("fast-check");
    for line in cleaned.lines() {
        let mut rest = line;
        while let Some(pos) = rest.find("bug_") {
            let before_ok = pos
                .checked_sub(1)
                .and_then(|p| rest.as_bytes().get(p))
                .is_none_or(|&b| !is_ident_byte(b));
            let slice = rest.get(pos..).unwrap_or_default();
            if before_ok {
                if let Some((bug, ident)) = parse_bug_ident(slice) {
                    let kind = if has_fc && (line.contains("fc.") || line.contains("property")) {
                        BugKind::Property
                    } else {
                        BugKind::Regression
                    };
                    hits.push(BugHit {
                        bug,
                        kind,
                        file: rel.to_string(),
                        name: ident,
                    });
                }
            }
            rest = slice.get(4..).unwrap_or_default();
        }
    }
}

/// Scan `root` for linked bug tests (`bug_<n>_*`) and simulation seeds (`bug-<n>.toml`).
/// When `fixed_bugs` is `Some`, only tests/seeds whose bug number is in `fixed_bugs` (merged `--repro`
/// or `bug`-labelled issues from drover's event log) are counted.
pub fn scan_bugs(root: &Path, lang: Option<Lang>, fixed_bugs: Option<&BTreeSet<u64>>) -> Result<BugReport> {
    let want_rust = matches!(lang, None | Some(Lang::Rust | Lang::Any));
    let want_ts = matches!(lang, None | Some(Lang::Ts | Lang::Any));
    let mut hits = Vec::new();
    for (rel, path) in walk_files(root)? {
        if let Some((bug, name)) = parse_seed_bug(&rel) {
            hits.push(BugHit {
                bug,
                kind: BugKind::Seed,
                file: rel,
                name,
            });
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
        if want_rust && ext == "rs" {
            if let Ok(src) = std::fs::read_to_string(&path) {
                scan_rust_file(&rel, &src, &mut hits);
            }
        } else if want_ts && is_ts_ext(ext) {
            if let Ok(src) = std::fs::read_to_string(&path) {
                scan_ts_file(&rel, &src, &mut hits);
            }
        }
    }
    if let Some(allowed) = fixed_bugs {
        hits.retain(|h| allowed.contains(&h.bug));
    }
    let mut by_bug: BTreeMap<u64, BugSummary> = BTreeMap::new();
    for h in &hits {
        match by_bug.get_mut(&h.bug) {
            Some(slot) if h.kind > slot.kind => {
                slot.kind = h.kind;
                slot.file.clone_from(&h.file);
                slot.name.clone_from(&h.name);
            }
            Some(_) => {}
            None => {
                by_bug.insert(
                    h.bug,
                    BugSummary {
                        bug: h.bug,
                        kind: h.kind,
                        file: h.file.clone(),
                        name: h.name.clone(),
                    },
                );
            }
        }
    }
    let covered: Vec<BugSummary> = by_bug.into_values().collect();
    Ok(BugReport {
        root: root.display().to_string(),
        count: covered.len(),
        covered,
        hits,
    })
}

/// Count surviving mutants in `.gatekeeper/baseline/rust-mutants.txt` under `root` (0 when absent).
pub fn count_mutant_survivors(root: &Path) -> Result<MutantReport> {
    let baseline_rel = rust_mutants_baseline();
    let baseline = root.join(&baseline_rel);
    let configured = std::fs::read_to_string(root.join(crate::needs::path(crate::needs::Need::GatekeeperConfig)))
        .is_ok_and(|text| text.contains("[rust.mutants]"));
    let survivors = match std::fs::read_to_string(&baseline) {
        Ok(text) => text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .count(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e).with_context(|| format!("reading {}", baseline.display())),
    };
    Ok(MutantReport {
        root: root.display().to_string(),
        baseline_path: baseline_rel,
        configured,
        survivors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("drv-ratchet-bugs-{name}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn scans_rust_regression_proptest_and_seed_links_without_false_positives() -> Result<()> {
        let dir = temp_dir("rust")?;
        std::fs::create_dir_all(dir.join("src"))?;
        std::fs::create_dir_all(dir.join("seeds"))?;
        std::fs::write(
            dir.join("src/lib.rs"),
            r##"
// fn bug_999_in_comment() {}
/* fn bug_998_in_block_comment() {} */
const S: &str = "fn bug_997_in_string() {}";
const R: &str = r#"fn bug_996_in_raw_string() {}"#;

#[test]
fn bug_12_handles_empty_input() {}

#[test]
fn bug_12_second_case() {}

#[proptest]
fn bug_34_roundtrip(x: u32) {}

proptest! {
    #[test]
    fn bug_56_monotone(a in 0..10u32) {}
}

#[test]
fn bug_99999_not_a_fixed_bug() {}
"##,
        )?;
        std::fs::write(dir.join("seeds/bug-78.toml"), "seed = 1\n")?;
        std::fs::write(dir.join("seeds/bug-0.toml"), "ignored zero\n")?;

        let unfiltered = scan_bugs(&dir, Some(Lang::Rust), None)?;
        assert_eq!(unfiltered.count, 5, "{unfiltered:?}");

        // With drover's fixed-bug set, bogus `bug_99999_*` is excluded and only known fixed bugs count.
        let fixed: BTreeSet<u64> = [12, 34, 56, 78].into_iter().collect();
        let rep = scan_bugs(&dir, Some(Lang::Rust), Some(&fixed))?;
        assert_eq!(rep.count, 4, "{rep:?}");
        let summary: Vec<(u64, BugKind)> = rep.covered.iter().map(|b| (b.bug, b.kind)).collect();
        assert_eq!(
            summary,
            [
                (12, BugKind::Regression),
                (34, BugKind::Property),
                (56, BugKind::Property),
                (78, BugKind::Seed),
            ]
        );

        // An empty fixed-bug set counts 0 even when tests named `bug_*` exist.
        let empty = BTreeSet::new();
        assert_eq!(scan_bugs(&dir, Some(Lang::Rust), Some(&empty))?.count, 0);
        assert_eq!(parse_fixed_bugs_list(&format_fixed_bugs_list(&fixed)), fixed);
        assert!(parse_fixed_bugs_list(&format_fixed_bugs_list(&empty)).is_empty());

        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn scans_ts_bug_tests_and_ignores_comments() -> Result<()> {
        let dir = temp_dir("ts")?;
        std::fs::create_dir_all(dir.join("tests"))?;
        std::fs::write(
            dir.join("tests/app.test.ts"),
            r#"
import fc from "fast-check";
// test("bug_99_commented", () => {});
test("bug_15_handles_null", () => {});
it("bug_22_property_roundtrip", () => fc.assert(fc.property(fc.integer(), () => true)));
test("bug_99999_bogus", () => {});
"#,
        )?;
        let fixed: BTreeSet<u64> = [15, 22].into_iter().collect();
        let rep = scan_bugs(&dir, Some(Lang::Ts), Some(&fixed))?;
        assert_eq!(rep.count, 2, "{rep:?}");
        let summary: Vec<(u64, BugKind)> = rep.covered.iter().map(|b| (b.bug, b.kind)).collect();
        assert_eq!(summary, [(15, BugKind::Regression), (22, BugKind::Property)]);
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn counts_rust_mutant_survivors_including_absent_baseline_and_drover_repo() -> Result<()> {
        let dir = temp_dir("mutants")?;
        let absent = count_mutant_survivors(&dir)?;
        assert_eq!(absent.survivors, 0);
        assert!(!absent.configured);

        std::fs::create_dir_all(dir.join(".gatekeeper/baseline"))?;
        std::fs::write(dir.join(".gatekeeper/config.toml"), "[rust.mutants]\npaths = []\n")?;
        std::fs::write(
            dir.join(rust_mutants_baseline()),
            "# comment\ncrates/a.rs: m1\n\ncrates/a.rs: m2\n",
        )?;
        let rep = count_mutant_survivors(&dir)?;
        assert_eq!(rep.survivors, 2);
        assert!(rep.configured);
        drop(std::fs::remove_dir_all(&dir));

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let own = count_mutant_survivors(&repo_root)?;
        assert!(own.configured);
        let expected = match std::fs::read_to_string(repo_root.join(rust_mutants_baseline())) {
            Ok(text) => text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .count(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e.into()),
        };
        assert_eq!(
            own.survivors, expected,
            "expected drover's rust-mutants baseline count to match file"
        );
        Ok(())
    }
}
