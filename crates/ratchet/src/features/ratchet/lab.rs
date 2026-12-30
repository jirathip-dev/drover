use super::check::Lab;
use super::measure::{self, Runner};
use super::recipe::{self, Metric, Resolved, Tree};
use crate::config::RepoConfig;
use crate::process::{is_host_fault, Stop};
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

mod base;
mod names;
mod shell;

pub use shell::ShellRunner;

pub(super) use crate::git::out as git;
use crate::git::{bytes as git_bytes, raw as git_raw};

pub fn head_sha(dir: &Path) -> String {
    git(dir, &["rev-parse", "HEAD"]).unwrap_or_else(|_| "unknown".into())
}

pub fn host_name() -> String {
    Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

pub(crate) fn drover_exe() -> String {
    std::env::current_exe().map_or_else(|_| "drover".into(), |p| p.display().to_string())
}

const MAX_GIT_SYMLINK_HOPS: usize = 8;

enum GitTreeEntry {
    File(String),
    Symlink(String),
    Tree,
    Other,
}

fn parse_ls_tree_entry(raw: &[u8], expected_path: &str) -> Option<GitTreeEntry> {
    let record = raw.split(|&b| b == 0).next().filter(|r| !r.is_empty())?;
    let tab = record.iter().position(|&b| b == b'\t')?;
    let header = std::str::from_utf8(record.get(..tab)?).ok()?;
    let path = std::str::from_utf8(record.get(tab.saturating_add(1)..)?).ok()?;
    if path != expected_path {
        return None;
    }
    let mut parts = header.split_whitespace();
    let mode = parts.next()?;
    let kind = parts.next()?;
    let oid = parts.next()?;
    match (mode, kind) {
        ("100644" | "100755", "blob") => Some(GitTreeEntry::File(oid.to_string())),
        ("120000", "blob") => Some(GitTreeEntry::Symlink(oid.to_string())),
        ("040000", "tree") => Some(GitTreeEntry::Tree),
        _ => Some(GitTreeEntry::Other),
    }
}

fn normalize_git_rel_path(base_dir: &[String], target: &str) -> Option<Vec<String>> {
    if target.is_empty() || target.starts_with('/') {
        return None;
    }
    let mut parts = base_dir.to_vec();
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            normal => parts.push(normal.to_string()),
        }
    }
    (!parts.is_empty()).then_some(parts)
}

fn strict_rel_parts(path: &str) -> Result<Vec<&str>> {
    let parts: Vec<&str> = Path::new(path)
        .components()
        .map(|c| match c {
            std::path::Component::Normal(seg) => seg
                .to_str()
                .ok_or_else(|| anyhow!("invalid relative config path `{path}`")),
            _ => bail!("invalid relative config path `{path}`"),
        })
        .collect::<Result<Vec<_>>>()?;
    if parts.is_empty() {
        bail!("invalid relative config path `{path}`");
    }
    Ok(parts)
}

pub(crate) struct GitTree<'a> {
    pub dir: &'a Path,
    pub sha: &'a str,
}

impl GitTree<'_> {
    fn ls_entry(&self, rel: &str) -> Result<Option<GitTreeEntry>> {
        let raw = git_bytes(self.dir, &["--literal-pathspecs", "ls-tree", "-z", self.sha, "--", rel])?;
        Ok(parse_ls_tree_entry(&raw, rel))
    }

    fn read_blob(&self, oid: &str) -> Result<Vec<u8>> {
        git_bytes(self.dir, &["cat-file", "blob", oid])
    }

    fn expand_symlink(&self, dir_parts: &[String], oid: &str, rest: &[String]) -> Result<Option<Vec<String>>> {
        let raw = self.read_blob(oid)?;
        let Ok(target) = std::str::from_utf8(&raw) else {
            return Ok(None);
        };
        let Some(mut resolved) = normalize_git_rel_path(dir_parts, target) else {
            return Ok(None);
        };
        resolved.extend(rest.iter().cloned());
        Ok(Some(resolved))
    }

    fn expand_symlink_parent(&self, parts: &[String]) -> Result<Option<Vec<String>>> {
        for i in 1..parts.len() {
            let prefix = parts.get(..i).unwrap_or(&[]).join("/");
            match self.ls_entry(&prefix)? {
                Some(GitTreeEntry::Symlink(oid)) => {
                    let parent = parts.get(..i.saturating_sub(1)).unwrap_or(&[]);
                    let rest = parts.get(i..).unwrap_or(&[]);
                    return self.expand_symlink(parent, &oid, rest);
                }
                Some(GitTreeEntry::Tree) => {}
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    fn resolve_blob(&self, path: &str) -> Result<Option<String>> {
        let Some(mut parts) = normalize_git_rel_path(&[], path) else {
            return Ok(None);
        };
        for _ in 0..=MAX_GIT_SYMLINK_HOPS {
            let joined = parts.join("/");
            match self.ls_entry(&joined)? {
                Some(GitTreeEntry::File(oid)) => return Ok(Some(oid)),
                Some(GitTreeEntry::Symlink(oid)) => {
                    let parent = parts.get(..parts.len().saturating_sub(1)).unwrap_or(&[]);
                    let Some(next) = self.expand_symlink(parent, &oid, &[])? else {
                        return Ok(None);
                    };
                    parts = next;
                }
                Some(GitTreeEntry::Tree | GitTreeEntry::Other) => return Ok(None),
                None => {
                    let Some(expanded) = self.expand_symlink_parent(&parts)? else {
                        return Ok(None);
                    };
                    parts = expanded;
                }
            }
        }
        Ok(None)
    }

    fn read_recipe_strict(&self, path: &str) -> Result<Option<String>> {
        let parts = strict_rel_parts(path)?;
        for i in 1..parts.len() {
            let prefix = parts.get(..i).unwrap_or(&[]).join("/");
            match self.ls_entry(&prefix)? {
                None => return Ok(None),
                Some(GitTreeEntry::Tree) => {}
                Some(GitTreeEntry::Symlink(_)) => bail!("refusing to follow symlink at {prefix}"),
                Some(_) => bail!("expected directory at {prefix}"),
            }
        }
        let joined = parts.join("/");
        let oid = match self.ls_entry(&joined)? {
            None => return Ok(None),
            Some(GitTreeEntry::File(oid)) => oid,
            Some(_) => bail!("refusing to read non-regular file {joined}"),
        };
        let max = crate::setup_scan::MAX_CHECKOUT_CONFIG_BYTES;
        let size = git(self.dir, &["cat-file", "-s", &oid])?
            .parse::<usize>()
            .with_context(|| format!("parsing blob size for {joined}"))?;
        if size > max {
            bail!("{joined} exceeds max size ({max} bytes)");
        }
        let bytes = self.read_blob(&oid)?;
        if bytes.len() > max {
            bail!("{joined} exceeds max size ({max} bytes)");
        }
        String::from_utf8(bytes)
            .map(Some)
            .with_context(|| format!("invalid UTF-8 in {joined}"))
    }
}

impl Tree for GitTree<'_> {
    fn exists(&self, path: &str) -> bool {
        self.resolve_blob(path).ok().flatten().is_some()
    }

    fn read(&self, path: &str) -> Result<Option<String>> {
        let Some(oid) = self.resolve_blob(path)? else {
            return Ok(None);
        };
        let bytes = self.read_blob(&oid)?;
        String::from_utf8(bytes)
            .map(Some)
            .with_context(|| format!("invalid UTF-8 in {path}"))
    }

    fn read_recipe(&self, path: &str) -> Result<Option<String>> {
        self.read_recipe_strict(path)
    }
}

pub struct GitLab {
    head: PathBuf,
    integration: String,
    max_secs: u64,
    deadline: Instant,
    base: Option<String>,
    base_dir: Option<PathBuf>,
    runner: ShellRunner,
}

impl GitLab {
    pub fn new(head: &Path, integration: &str, max_minutes: u64, total_minutes: u64) -> Self {
        Self {
            head: head.to_path_buf(),
            integration: integration.to_string(),
            max_secs: max_minutes.saturating_mul(60),
            deadline: Instant::now() + Duration::from_secs(total_minutes.saturating_mul(60)),
            base: None,
            base_dir: None,
            runner: ShellRunner::default(),
        }
    }

    #[must_use]
    pub fn with_fixed_bugs(mut self, fixed_bugs: BTreeSet<u64>) -> Self {
        self.runner = self.runner.with_fixed_bugs(fixed_bugs);
        self
    }

    /// Measures in the shell and environment of `cfg`'s check, and masks what must not be shown.
    #[must_use]
    pub fn for_repo(mut self, cfg: &RepoConfig) -> Self {
        self.runner = self.runner.for_repo(cfg);
        self
    }
}

impl Lab for GitLab {
    fn hold_lease(&mut self, lease: std::fs::File) {
        self.runner.hold(lease);
    }

    fn finish_by(&mut self, end: Instant) {
        self.deadline = self.deadline.min(end);
    }

    fn stop_when(&mut self, stop: Stop) {
        self.runner.stop = Some(stop);
    }

    fn mask(&self, text: &str) -> String {
        self.runner.mask(text)
    }

    fn compare_with(&mut self, base: &str) -> Result<()> {
        self.base = Some(base.to_string());
        self.base_dir = None;
        Ok(())
    }

    fn base_sha(&mut self) -> Result<String> {
        if let Some(sha) = &self.base {
            return Ok(sha.clone());
        }
        let base = format!("origin/{}", self.integration);
        if let Err(e) = git(
            &self.head,
            &["rev-parse", "--verify", "--quiet", &format!("{base}^{{commit}}")],
        ) {
            ensure!(!is_host_fault(&e), e);
            bail!(
                "`{base}` is missing in {}: the PR's base can't be found until `git fetch origin {}` succeeds",
                self.head.display(),
                self.integration
            );
        }
        let sha = git(&self.head, &["merge-base", &base, "HEAD"])?;
        self.base = Some(sha.clone());
        Ok(sha)
    }

    fn host(&self) -> String {
        host_name()
    }

    fn resolve(&mut self, job: &str) -> Result<Resolved> {
        let sha = self.base_sha()?;
        recipe::resolve(
            &GitTree {
                dir: &self.head,
                sha: &sha,
            },
            job,
        )
    }

    fn changed_files(&mut self) -> Result<Vec<String>> {
        let sha = self.base_sha()?;
        Ok(git_raw(&self.head, &["diff", "-z", "--name-only", &sha, "HEAD"])?
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(String::from)
            .collect())
    }

    fn ab(&mut self, metric: &Metric) -> Result<(Vec<f64>, Vec<f64>)> {
        self.both_sides(|runner, base, head, limits| {
            measure::interleaved(runner, base, head, metric, &drover_exe(), limits)
        })
    }

    fn names(&mut self, metric: &Metric) -> Result<Option<super::lower_counts::Names>> {
        self.names_between(metric)
    }

    fn law_list_change(&mut self) -> Result<Option<super::invariants::LawListChange>> {
        let sha = self.base_sha()?;
        let base = law_gates_at(&self.head, &sha)?;
        let head = super::invariants::scan_law_gates_dir(&self.head)?;
        let change = super::invariants::diff_law_lists(&base, &head);
        Ok(change.map(|change| change.shown(|text| self.mask(text))))
    }
}

pub fn law_change_between(
    dir: &Path,
    tip: &str,
    head: &str,
    cfg: &RepoConfig,
) -> Result<Option<super::invariants::LawListChange>> {
    let base = git(dir, &["merge-base", tip, head])?;
    let change = super::invariants::diff_law_lists(&law_gates_at(dir, &base)?, &law_gates_at(dir, head)?);
    let runner = ShellRunner::default().for_repo(cfg);
    Ok(change.map(|change| change.shown(|text| runner.mask(text))))
}

fn law_gates_at(dir: &Path, sha: &str) -> Result<Vec<super::invariants::LawGate>> {
    let listing = git_raw(
        dir,
        &[
            "ls-tree",
            "-z",
            "-r",
            "--name-only",
            sha,
            super::invariants::gates_dir(),
        ],
    )?;
    let mut paths: Vec<&str> = listing
        .split('\0')
        .filter(|p| {
            Path::new(p)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
        })
        .collect();
    paths.sort_unstable();
    let mut out = Vec::new();
    for path in paths {
        let stem = Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let text = git_raw(dir, &["show", &format!("{sha}:{path}")])?;
        out.extend(super::invariants::parse_law_gate(stem, path, &text));
    }
    Ok(out)
}

enum BuiltinScanner {
    Bugs {
        root: PathBuf,
        lang: Option<recipe::Lang>,
        mutants: bool,
    },
    Invariants {
        root: PathBuf,
        kind: String,
        lang: Option<recipe::Lang>,
    },
}

fn strip_drover_prefix(cmd: &str) -> Option<&str> {
    let trimmed = cmd.trim();
    let exe = drover_exe();
    let quoted = measure::shell_quote(&exe);
    for prefix in [quoted.as_str(), exe.as_str()] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            if rest.starts_with(char::is_whitespace) {
                return Some(rest.trim_start());
            }
        }
    }
    None
}

fn parse_scanner_lang(raw: &str) -> Option<recipe::Lang> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "rust" | "rs" => Some(recipe::Lang::Rust),
        "ts" | "typescript" | "js" | "javascript" => Some(recipe::Lang::Ts),
        "swift" => Some(recipe::Lang::Swift),
        "python" | "py" => Some(recipe::Lang::Python),
        "go" => Some(recipe::Lang::Go),
        "any" => Some(recipe::Lang::Any),
        _ => None,
    }
}

fn has_shell_meta(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '|' | '&' | ';' | '>' | '<' | '`' | '$' | '\n' | '(' | ')' | '\'' | '"' | '\\' | '*' | '?' | '[' | ']'
        )
    })
}

fn parse_builtin_scanner(cwd: &Path, cmd: &str) -> Option<BuiltinScanner> {
    let rest = strip_drover_prefix(cmd)?;
    if has_shell_meta(rest) {
        return None;
    }
    let mut args = rest.split_whitespace();
    if args.next() != Some("ratchet") {
        return None;
    }
    match args.next()? {
        "bugs" => parse_bugs_args(cwd, args),
        "invariants" => parse_invariants_args(cwd, args),
        _ => None,
    }
}

fn parse_bugs_args<'a>(cwd: &Path, mut args: impl Iterator<Item = &'a str>) -> Option<BuiltinScanner> {
    let mut root = cwd.to_path_buf();
    let mut lang = None;
    let mut mutants = false;
    while let Some(arg) = args.next() {
        match arg {
            "--root" => root = cwd.join(args.next()?),
            "--lang" => lang = Some(parse_scanner_lang(args.next()?)?),
            "--mutants" => mutants = true,
            _ => return None,
        }
    }
    Some(BuiltinScanner::Bugs { root, lang, mutants })
}

fn parse_invariants_args<'a>(cwd: &Path, mut args: impl Iterator<Item = &'a str>) -> Option<BuiltinScanner> {
    let mut root = cwd.to_path_buf();
    let mut kind = String::from(super::invariants::DEFAULT_KIND);
    let mut lang = None;
    while let Some(arg) = args.next() {
        match arg {
            "--root" => root = cwd.join(args.next()?),
            "--kind" => {
                let normalized = args.next()?.trim().to_ascii_lowercase();
                if !matches!(normalized.as_str(), "laws" | "kani" | "proptest" | "all") {
                    return None;
                }
                kind = normalized;
            }
            "--lang" => lang = Some(parse_scanner_lang(args.next()?)?),
            _ => return None,
        }
    }
    Some(BuiltinScanner::Invariants { root, kind, lang })
}

fn run_builtin_scanner(scanner: BuiltinScanner, fixed_bugs: Option<&BTreeSet<u64>>) -> Result<String> {
    let count = match scanner {
        BuiltinScanner::Bugs {
            root, mutants: true, ..
        } => super::bugs::count_mutant_survivors(&root)?.survivors,
        BuiltinScanner::Bugs {
            root,
            lang,
            mutants: false,
        } => super::bugs::scan_bugs(&root, lang, fixed_bugs)?.count,
        BuiltinScanner::Invariants { root, kind, lang } => {
            let rep = super::invariants::scan_invariants(&root, lang)?;
            match kind.as_str() {
                "laws" => rep.laws_count,
                "kani" => rep.kani_count,
                "proptest" => rep.proptest_count,
                "all" => rep.total,
                other => bail!("unknown --kind `{other}`"),
            }
        }
    };
    Ok(format!("{count}\n"))
}

#[cfg(test)]
mod tests;
